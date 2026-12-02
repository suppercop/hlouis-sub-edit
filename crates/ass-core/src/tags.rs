//! Lossless ASS override-tag parser and serializer.
//!
//! Splits dialogue `Text` into `{...}` override blocks, plain text, `\N`/`\n`/`\h` escapes,
//! and drawing segments (`\p` > 0). Re-serializing the parsed block stream reproduces the
//! original `Text` byte-for-byte for every valid UTF-8 input.

/// Top-level block inside an ASS event's `Text` field.
#[derive(Debug, Clone, PartialEq)]
pub enum TextBlock {
    /// Override block enclosed in `{...}` (or unclosed `{...` at end of line).
    Override {
        items: Vec<OverrideItem>,
        /// `true` if a closing `}` was present in the input.
        closed: bool,
    },
    /// Plain dialogue text (outside override blocks and drawing mode).
    Plain(String),
    /// ASS inline escape (`\N`, `\n`, `\h`).
    Escape(EscapeKind),
    /// Vector drawing commands emitted while `\p` drawing level > 0.
    Drawing { level: u32, commands: String },
}

/// ASS inline escape sequences outside override blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeKind {
    /// `\N` hard line break.
    HardNewline,
    /// `\n` soft line break.
    SoftNewline,
    /// `\h` non-breaking space.
    HardSpace,
}

impl EscapeKind {
    /// Returns the exact ASS escape string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HardNewline => r"\N",
            Self::SoftNewline => r"\n",
            Self::HardSpace => r"\h",
        }
    }
}

/// Single item inside an `{...}` override block.
#[derive(Debug, Clone, PartialEq)]
pub enum OverrideItem {
    /// Override tag starting with `\`.
    Tag(OverrideTag),
    /// Raw comment text inside `{...}` not preceded by `\`.
    Comment(String),
}

/// Parsed override tag with both structured arguments and exact raw text for lossless serialization.
#[derive(Debug, Clone, PartialEq)]
pub struct OverrideTag {
    /// Tag name without leading `\` (e.g. `"pos"`, `"t"`, `"clip"`, `"kf"`).
    pub name: String,
    /// Parsed structured argument representation.
    pub args: TagArgs,
    /// Exact raw argument substring after `\name` for byte-identical round-trip.
    pub raw_args: String,
}

/// Karaoke timing tag variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KaraokeKind {
    /// `\k`
    K,
    /// `\kf`
    Kf,
    /// `\K`
    CapitalK,
    /// `\ko`
    Ko,
    /// `\kt`
    Kt,
}

/// Structured arguments for well-known ASS override tags.
#[derive(Debug, Clone, PartialEq)]
pub enum TagArgs {
    /// `\pos(x, y)` or `\org(x, y)`.
    Point { x: f64, y: f64 },
    /// `\move(x1, y1, x2, y2 [, t1, t2])`.
    Move {
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
        t1: Option<i64>,
        t2: Option<i64>,
    },
    /// `\fad(t1, t2)`.
    Fad { t1: i64, t2: i64 },
    /// `\fade(a1, a2, a3, t1, t2, t3, t4)`.
    Fade {
        a1: i64,
        a2: i64,
        a3: i64,
        t1: i64,
        t2: i64,
        t3: i64,
        t4: i64,
    },
    /// Rectangular `\clip(x1, y1, x2, y2)` or `\iclip(...)`.
    ClipRect {
        inverted: bool,
        x1: f64,
        y1: f64,
        x2: f64,
        y2: f64,
    },
    /// Vector `\clip([scale,] drawing_commands)` or `\iclip(...)`.
    ClipVector {
        inverted: bool,
        scale: u32,
        commands: String,
    },
    /// `\t([t1, t2, [accel,]] \tags...)`.
    Transform {
        t1: Option<i64>,
        t2: Option<i64>,
        accel: Option<f64>,
        items: Vec<OverrideItem>,
    },
    /// Karaoke `\k`, `\kf`, `\K`, `\ko`, `\kt` duration in centiseconds.
    Karaoke { kind: KaraokeKind, duration_cs: i64 },
    /// `\p<level>` drawing mode toggle.
    DrawingMode(u32),
    /// Any other or malformed tag kept as raw argument text.
    Raw(String),
}

/// Parses an ASS event `Text` field into a lossless stream of [`TextBlock`]s.
#[must_use]
pub fn parse_text_blocks(text: &str) -> Vec<TextBlock> {
    let mut blocks = Vec::new();
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_level: u32 = 0;

    while i < len {
        if bytes[i] == b'{' {
            i += 1;
            let (items, next_i, closed) = parse_override_block(text, i, &mut drawing_level);
            blocks.push(TextBlock::Override { items, closed });
            i = next_i;
        } else {
            let next_brace = bytes[i..]
                .iter()
                .position(|&b| b == b'{')
                .map_or(len, |rel| i + rel);
            let segment = &text[i..next_brace];
            if drawing_level > 0 {
                blocks.push(TextBlock::Drawing {
                    level: drawing_level,
                    commands: segment.to_owned(),
                });
            } else {
                parse_plain_segment(segment, &mut blocks);
            }
            i = next_brace;
        }
    }

    blocks
}

/// Re-serializes a [`TextBlock`] slice back into exact ASS `Text`.
#[must_use]
pub fn serialize_text_blocks(blocks: &[TextBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        match block {
            TextBlock::Override { items, closed } => {
                out.push('{');
                for item in items {
                    write_override_item(&mut out, item);
                }
                if *closed {
                    out.push('}');
                }
            }
            TextBlock::Plain(s) | TextBlock::Drawing { commands: s, .. } => out.push_str(s),
            TextBlock::Escape(esc) => out.push_str(esc.as_str()),
        }
    }
    out
}

fn write_override_item(out: &mut String, item: &OverrideItem) {
    match item {
        OverrideItem::Comment(c) => out.push_str(c),
        OverrideItem::Tag(tag) => {
            out.push('\\');
            out.push_str(&tag.name);
            out.push_str(&tag.raw_args);
        }
    }
}

fn parse_plain_segment(segment: &str, blocks: &mut Vec<TextBlock>) {
    let bytes = segment.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut plain_start = 0usize;

    while i < len {
        // `\` (0x5C) is ASCII and never appears inside multi-byte UTF-8 sequences.
        if bytes[i] == b'\\' && i + 1 < len {
            let esc = match bytes[i + 1] {
                b'N' => Some(EscapeKind::HardNewline),
                b'n' => Some(EscapeKind::SoftNewline),
                b'h' => Some(EscapeKind::HardSpace),
                _ => None,
            };
            if let Some(kind) = esc {
                if i > plain_start {
                    blocks.push(TextBlock::Plain(segment[plain_start..i].to_owned()));
                }
                blocks.push(TextBlock::Escape(kind));
                i += 2;
                plain_start = i;
                continue;
            }
        }
        i += 1;
    }

    if plain_start < len {
        blocks.push(TextBlock::Plain(segment[plain_start..len].to_owned()));
    }
}

const MAX_TRANSFORM_DEPTH: usize = 32;

fn parse_override_block(
    text: &str,
    i: usize,
    drawing_level: &mut u32,
) -> (Vec<OverrideItem>, usize, bool) {
    parse_override_block_depth(text, i, drawing_level, 0)
}

fn parse_override_block_depth(
    text: &str,
    i: usize,
    drawing_level: &mut u32,
    depth: usize,
) -> (Vec<OverrideItem>, usize, bool) {
    let mut items = Vec::new();
    let (next, closed) = scan_override_block(text, i, |raw| match raw {
        RawOverrideItem::Comment(c) => items.push(OverrideItem::Comment(c.to_owned())),
        RawOverrideItem::Tag { name, raw_args } => {
            let args = parse_tag_args_depth(name, raw_args, depth);
            if let TagArgs::DrawingMode(lvl) = args {
                *drawing_level = lvl;
            } else if name == "r" {
                *drawing_level = 0;
            }
            items.push(OverrideItem::Tag(OverrideTag {
                name: name.to_owned(),
                args,
                raw_args: raw_args.to_owned(),
            }));
        }
    });
    (items, next, closed)
}

/// Borrowed view of one item inside an override block (no allocation, no argument parsing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RawOverrideItem<'a> {
    /// Free text between tags inside `{...}`.
    Comment(&'a str),
    /// A `\name` tag with its exact raw argument text.
    Tag {
        /// Tag name without the leading backslash.
        name: &'a str,
        /// Raw argument text following the name.
        raw_args: &'a str,
    },
}

/// Scans the override block whose contents begin at byte `start` (just after `{`), calling `f`
/// for every item. Returns the byte offset after the block (past `}` when closed) and whether
/// the closing brace was present. This is the zero-allocation core shared by
/// [`parse_text_blocks`].
pub fn scan_override_block<'a>(
    text: &'a str,
    start: usize,
    mut f: impl FnMut(RawOverrideItem<'a>),
) -> (usize, bool) {
    let bytes = text.as_bytes();
    let len = bytes.len();
    if start >= len || !text.is_char_boundary(start) {
        return (start.min(len), false);
    }
    let mut i = start;

    while i < len && bytes[i] != b'}' {
        if bytes[i] != b'\\' {
            let cstart = i;
            // `}` and `\` are ASCII (< 0x80) and never occur in multi-byte UTF-8 sequences.
            while i < len && bytes[i] != b'}' && bytes[i] != b'\\' {
                i += 1;
            }
            f(RawOverrideItem::Comment(&text[cstart..i]));
            continue;
        }

        i += 1; // consume the backslash
        let (tag_name, after_name) = match_tag_name(bytes, i);
        i = after_name;

        let arg_start = i;
        if tag_name == "t" {
            // Only `\t(...)` may contain nested `\` override tags inside parentheses.
            let mut paren_depth: u32 = 0;
            let mut saw_open_paren = false;
            while i < len && bytes[i] != b'}' {
                let b = bytes[i];
                if b == b'(' {
                    paren_depth = paren_depth.saturating_add(1);
                    saw_open_paren = true;
                    i += 1;
                } else if b == b')' {
                    if paren_depth > 0 {
                        paren_depth -= 1;
                        i += 1;
                        if saw_open_paren && paren_depth == 0 {
                            break;
                        }
                    } else {
                        i += 1;
                    }
                } else if b == b'\\' && paren_depth == 0 {
                    break;
                } else {
                    i += 1;
                }
            }
        } else {
            while i < len && bytes[i] != b'}' && bytes[i] != b'\\' {
                i += 1;
            }
        }

        f(RawOverrideItem::Tag {
            name: tag_name,
            raw_args: &text[arg_start..i],
        });
    }

    let closed = i < len && bytes[i] == b'}';
    if closed {
        i += 1;
    }
    (i, closed)
}

/// Parses a karaoke tag (`k`, `kf`, `K`, `ko`, `kt`) with a valid integer duration.
#[must_use]
pub fn parse_karaoke_tag(name: &str, raw_args: &str) -> Option<(KaraokeKind, i64)> {
    let kind = match name {
        "k" => KaraokeKind::K,
        "kf" => KaraokeKind::Kf,
        "K" => KaraokeKind::CapitalK,
        "ko" => KaraokeKind::Ko,
        "kt" => KaraokeKind::Kt,
        _ => return None,
    };
    raw_args.trim().parse::<i64>().ok().map(|d| (kind, d))
}

/// Parses the structured arguments of tag `name` from its exact `raw_args` text.
#[must_use]
pub fn parse_tag_args(name: &str, raw_args: &str) -> TagArgs {
    parse_tag_args_depth(name, raw_args, 0)
}

fn parse_tag_args_depth(name: &str, raw_args: &str, depth: usize) -> TagArgs {
    match name {
        "pos" | "org" => {
            if let Some((nums, 2)) = parse_paren_f64_array::<2>(raw_args) {
                return TagArgs::Point {
                    x: nums[0],
                    y: nums[1],
                };
            }
        }
        "move" => {
            if let Some((nums, len)) = parse_paren_f64_array::<6>(raw_args)
                && (len == 4 || len == 6)
            {
                #[allow(clippy::cast_possible_truncation)]
                let (t1, t2) = if len == 6 {
                    (Some(nums[4].round() as i64), Some(nums[5].round() as i64))
                } else {
                    (None, None)
                };
                return TagArgs::Move {
                    x1: nums[0],
                    y1: nums[1],
                    x2: nums[2],
                    y2: nums[3],
                    t1,
                    t2,
                };
            }
        }
        "fad" => {
            if let Some((nums, 2)) = parse_paren_i64_array::<2>(raw_args) {
                return TagArgs::Fad {
                    t1: nums[0],
                    t2: nums[1],
                };
            }
        }
        "fade" => {
            if let Some((nums, 7)) = parse_paren_i64_array::<7>(raw_args) {
                return TagArgs::Fade {
                    a1: nums[0],
                    a2: nums[1],
                    a3: nums[2],
                    t1: nums[3],
                    t2: nums[4],
                    t3: nums[5],
                    t4: nums[6],
                };
            }
        }
        "clip" | "iclip" => {
            if let Some(args) = parse_clip_args(name == "iclip", raw_args) {
                return args;
            }
        }
        "t" => {
            if depth < MAX_TRANSFORM_DEPTH
                && let Some(inner) = strip_outer_parens(raw_args)
            {
                return parse_transform_args(inner, depth + 1);
            }
        }
        "k" | "kf" | "K" | "ko" | "kt" => {
            if let Ok(dur) = raw_args.trim().parse::<i64>() {
                let kind = match name {
                    "k" => KaraokeKind::K,
                    "kf" => KaraokeKind::Kf,
                    "K" => KaraokeKind::CapitalK,
                    "ko" => KaraokeKind::Ko,
                    _ => KaraokeKind::Kt,
                };
                return TagArgs::Karaoke {
                    kind,
                    duration_cs: dur,
                };
            }
        }
        "p" => {
            let trimmed = raw_args.trim();
            if trimmed.is_empty() {
                return TagArgs::DrawingMode(0);
            }
            if let Ok(lvl) = trimmed.parse::<i64>() {
                let clamped = if lvl <= 0 {
                    0
                } else {
                    u32::try_from(lvl).unwrap_or(u32::MAX)
                };
                return TagArgs::DrawingMode(clamped);
            }
        }
        _ => {}
    }
    TagArgs::Raw(raw_args.to_owned())
}

enum NumericCsvResult {
    Exact4([f64; 4]),
    WrongCount,
    NotNumeric,
}

fn classify_clip_numeric_csv(inner: &str) -> NumericCsvResult {
    let mut out = [0.0_f64; 4];
    let mut count = 0usize;
    for part in inner.split(',') {
        let Ok(v) = part.trim().parse::<f64>() else {
            return NumericCsvResult::NotNumeric;
        };
        if !v.is_finite() {
            return NumericCsvResult::NotNumeric;
        }
        if count < 4 {
            out[count] = v;
        }
        count += 1;
    }
    if count == 4 {
        NumericCsvResult::Exact4(out)
    } else {
        NumericCsvResult::WrongCount
    }
}

fn parse_clip_args(inverted: bool, raw_args: &str) -> Option<TagArgs> {
    let inner = strip_outer_parens(raw_args)?;
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return None;
    }
    match classify_clip_numeric_csv(trimmed) {
        NumericCsvResult::Exact4(nums) => {
            return Some(TagArgs::ClipRect {
                inverted,
                x1: nums[0],
                y1: nums[1],
                x2: nums[2],
                y2: nums[3],
            });
        }
        NumericCsvResult::WrongCount => {
            // Pure numeric list with != 4 elements is malformed, not vector drawing commands.
            return None;
        }
        NumericCsvResult::NotNumeric => {}
    }
    if let Some((scale_str, cmds)) = trimmed.split_once(',')
        && let Ok(scale) = scale_str.trim().parse::<u32>()
    {
        let cmds_trimmed = cmds.trim();
        if scale == 0 || cmds_trimmed.is_empty() {
            return None;
        }
        return Some(TagArgs::ClipVector {
            inverted,
            scale,
            commands: cmds_trimmed.to_owned(),
        });
    }
    Some(TagArgs::ClipVector {
        inverted,
        scale: 1,
        commands: trimmed.to_owned(),
    })
}

fn parse_transform_args(inner: &str, rec_depth: usize) -> TagArgs {
    let mut comma_positions = [0usize; 3];
    let mut comma_count = 0usize;
    let mut depth: u32 = 0;
    for (idx, b) in inner.bytes().enumerate() {
        match b {
            b'(' => depth = depth.saturating_add(1),
            b')' => depth = depth.saturating_sub(1),
            b'\\' if depth == 0 => break,
            b',' if depth == 0 && comma_count < 3 => {
                comma_positions[comma_count] = idx;
                comma_count += 1;
            }
            _ => {}
        }
    }

    let parse_finite = |s: &str| s.trim().parse::<f64>().ok().filter(|v| v.is_finite());

    let (t1, t2, accel, tags_str) = match comma_count {
        0 => (None, None, None, inner),
        1 => {
            let c0 = comma_positions[0];
            (None, None, parse_finite(&inner[..c0]), &inner[c0 + 1..])
        }
        2 => {
            let c0 = comma_positions[0];
            let c1 = comma_positions[1];
            (
                inner[..c0].trim().parse::<i64>().ok(),
                inner[c0 + 1..c1].trim().parse::<i64>().ok(),
                None,
                &inner[c1 + 1..],
            )
        }
        _ => {
            let c0 = comma_positions[0];
            let c1 = comma_positions[1];
            let c2 = comma_positions[2];
            (
                inner[..c0].trim().parse::<i64>().ok(),
                inner[c0 + 1..c1].trim().parse::<i64>().ok(),
                parse_finite(&inner[c1 + 1..c2]),
                &inner[c2 + 1..],
            )
        }
    };

    let mut dummy_level = 0u32;
    let (items, _, _) = parse_override_block_depth(tags_str, 0, &mut dummy_level, rec_depth);
    TagArgs::Transform {
        t1,
        t2,
        accel,
        items,
    }
}

fn strip_outer_parens(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    let after_open = trimmed.strip_prefix('(')?;
    let mut depth = 1u32;
    for (idx, b) in after_open.bytes().enumerate() {
        if b == b'(' {
            depth = depth.saturating_add(1);
        } else if b == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(&after_open[..idx]);
            }
        }
    }
    None
}

#[inline]
fn parse_paren_f64_array<const N: usize>(raw: &str) -> Option<([f64; N], usize)> {
    let inner = strip_outer_parens(raw)?;
    let mut out = [0.0_f64; N];
    let mut count = 0usize;
    for part in inner.split(',') {
        if count >= N {
            return None;
        }
        let v = part.trim().parse::<f64>().ok()?;
        if !v.is_finite() {
            return None;
        }
        out[count] = v;
        count += 1;
    }
    Some((out, count))
}

#[inline]
fn parse_paren_i64_array<const N: usize>(raw: &str) -> Option<([i64; N], usize)> {
    let inner = strip_outer_parens(raw)?;
    let mut out = [0_i64; N];
    let mut count = 0usize;
    for part in inner.split(',') {
        if count >= N {
            return None;
        }
        out[count] = part.trim().parse::<i64>().ok()?;
        count += 1;
    }
    Some((out, count))
}

#[inline]
fn match_candidates(
    rest: &[u8],
    start: usize,
    candidates: &[&'static str],
) -> Option<(&'static str, usize)> {
    for &tag in candidates {
        let tb = tag.as_bytes();
        if rest.starts_with(tb) {
            return Some((tag, start + tb.len()));
        }
    }
    None
}

/// First-byte dispatched tag name matcher (longest-first within each bucket, matching the
/// canonical ASS tag list).
#[inline]
fn match_tag_name(bytes: &[u8], start: usize) -> (&str, usize) {
    let rest = &bytes[start..];
    if let Some(&first) = rest.first() {
        let matched = match first {
            b'1' => match_candidates(rest, start, &["1img", "1vc", "1va", "1c", "1a"]),
            b'2' => match_candidates(rest, start, &["2img", "2vc", "2va", "2c", "2a"]),
            b'3' => match_candidates(rest, start, &["3img", "3vc", "3va", "3c", "3a"]),
            b'4' => match_candidates(rest, start, &["4img", "4vc", "4va", "4c", "4a"]),
            b'a' => match_candidates(rest, start, &["alpha", "an", "a"]),
            b'b' => match_candidates(rest, start, &["blur", "bord", "be", "b"]),
            b'c' => match_candidates(rest, start, &["clip", "c"]),
            b'f' => match_candidates(
                rest,
                start,
                &[
                    "fscx", "fscy", "fade", "fsvp", "fsc", "fsp", "frx", "fry", "frz", "fax",
                    "fay", "fad", "frs", "fn", "fs", "fe", "fr",
                ],
            ),
            b'i' => match_candidates(rest, start, &["iclip", "i"]),
            b'k' => match_candidates(rest, start, &["kf", "ko", "kt", "k"]),
            b'K' => Some(("K", start + 1)),
            b'm' => match_candidates(rest, start, &["move"]),
            b'o' => match_candidates(rest, start, &["org"]),
            b'p' => match_candidates(rest, start, &["pbo", "pos", "p"]),
            b'q' => Some(("q", start + 1)),
            b'r' => match_candidates(rest, start, &["rndx", "rndy", "rndz", "rnd", "r"]),
            b's' => match_candidates(rest, start, &["shad", "s"]),
            b't' => Some(("t", start + 1)),
            b'u' => Some(("u", start + 1)),
            b'x' => match_candidates(rest, start, &["xbord", "xshad"]),
            b'y' => match_candidates(rest, start, &["ybord", "yshad"]),
            _ => None,
        };
        if let Some(res) = matched {
            return res;
        }
    }

    let mut end = start;
    while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
        end += 1;
    }
    let slice = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
    (slice, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFERENCE_KNOWN_TAGS: &[&str] = &[
        "1img", "2img", "3img", "4img", "1vc", "2vc", "3vc", "4vc", "1va", "2va", "3va", "4va",
        "1c", "2c", "3c", "4c", "1a", "2a", "3a", "4a", "xbord", "ybord", "xshad", "yshad",
        "alpha", "fscx", "fscy", "iclip", "clip", "move", "fade", "blur", "bord", "shad", "fsvp",
        "rndx", "rndy", "rndz", "fsc", "fsp", "frx", "fry", "frz", "fax", "fay", "pbo", "pos",
        "org", "fad", "frs", "rnd", "fn", "fs", "fe", "fr", "kf", "ko", "kt", "be", "an", "a", "b",
        "i", "u", "s", "c", "k", "K", "p", "q", "r", "t",
    ];

    fn match_tag_name_reference(bytes: &[u8], start: usize) -> (&str, usize) {
        let rest = &bytes[start..];
        for &tag in REFERENCE_KNOWN_TAGS {
            let tb = tag.as_bytes();
            if rest.first() == Some(&tb[0]) && rest.starts_with(tb) {
                return (tag, start + tb.len());
            }
        }
        let mut end = start;
        while end < bytes.len() && bytes[end].is_ascii_alphabetic() {
            end += 1;
        }
        let slice = std::str::from_utf8(&bytes[start..end]).unwrap_or("");
        (slice, end)
    }

    #[test]
    fn first_byte_tag_dispatch_matches_reference_exhaustively() {
        for &tag in REFERENCE_KNOWN_TAGS {
            let sample = format!("{tag}123");
            assert_eq!(
                match_tag_name(sample.as_bytes(), 0),
                match_tag_name_reference(sample.as_bytes(), 0),
                "mismatch on known tag `{tag}`"
            );
            let sample_alpha = format!("{tag}xyz");
            assert_eq!(
                match_tag_name(sample_alpha.as_bytes(), 0),
                match_tag_name_reference(sample_alpha.as_bytes(), 0),
                "mismatch on known tag + alpha `{tag}`"
            );
        }
        for unknown in [
            "",
            "1",
            "1x",
            "unknownTag42",
            "mov(1,2)",
            "or(1,2)",
            "xb2",
            "yb2",
            "z99",
            "Tiếng",
            "(1,2)",
        ] {
            assert_eq!(
                match_tag_name(unknown.as_bytes(), 0),
                match_tag_name_reference(unknown.as_bytes(), 0),
                "mismatch on input `{unknown}`"
            );
        }
    }

    #[test]
    fn parses_known_tags_and_round_trips_losslessly() {
        let line = r"{comment\pos(960,540)\org(100,200)\move(10,20,30,40,0,500)\fad(150,200)\t(0,400,1.5,\frz360\alpha&HFF&)\clip(0,0,100,50)\iclip(2,m 0 0 l 10 10)\k25\kf40\K10\ko15\unknownTag42}Hello\NWorld\nFoo\hBar{\p1}m 0 0 l 50 0 50 50{\p0}Done";
        let blocks = parse_text_blocks(line);
        assert_eq!(serialize_text_blocks(&blocks), line);

        // Verify structured tag parsing.
        let TextBlock::Override { items, closed } = &blocks[0] else {
            panic!("expected override block");
        };
        assert!(*closed);
        assert!(matches!(&items[0], OverrideItem::Comment(c) if c == "comment"));
        assert!(matches!(
            &items[1],
            OverrideItem::Tag(OverrideTag {
                args: TagArgs::Point { x, y },
                ..
            }) if (*x - 960.0).abs() < 1e-6 && (*y - 540.0).abs() < 1e-6
        ));
        assert!(matches!(
            &items[5],
            OverrideItem::Tag(OverrideTag {
                args: TagArgs::Transform {
                    t1: Some(0),
                    t2: Some(400),
                    accel: Some(_),
                    items: nested,
                },
                ..
            }) if nested.len() == 2
        ));
        assert!(matches!(
            &items[6],
            OverrideItem::Tag(OverrideTag {
                args: TagArgs::ClipRect {
                    inverted: false,
                    ..
                },
                ..
            })
        ));
        assert!(matches!(
            &items[7],
            OverrideItem::Tag(OverrideTag {
                args: TagArgs::ClipVector {
                    inverted: true,
                    scale: 2,
                    ..
                },
                ..
            })
        ));
        assert!(blocks.iter().any(|b| matches!(
            b,
            TextBlock::Drawing { level: 1, commands } if commands == "m 0 0 l 50 0 50 50"
        )));
    }

    #[test]
    fn preserves_unclosed_override_block() {
        let line = r"Hello {\pos(1,2) unclosed";
        let blocks = parse_text_blocks(line);
        assert_eq!(serialize_text_blocks(&blocks), line);
        assert!(matches!(
            blocks.last(),
            Some(TextBlock::Override { closed: false, .. })
        ));
    }

    #[test]
    fn unbalanced_paren_in_fn_does_not_swallow_following_tags_and_bare_p_resets_drawing() {
        let line = r"{\fnArial (Bold\fs40\pos(10,20) trailing}{\p1}m 0 0{\p}Visible{\p1}m 1 1{\r}AlsoVisible";
        let blocks = parse_text_blocks(line);
        assert_eq!(serialize_text_blocks(&blocks), line);
        let TextBlock::Override { items, .. } = &blocks[0] else {
            panic!("expected override");
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(
            &items[1],
            OverrideItem::Tag(OverrideTag { name, raw_args, .. }) if name == "fs" && raw_args == "40"
        ));
        assert!(matches!(
            &items[2],
            OverrideItem::Tag(OverrideTag {
                name,
                args: TagArgs::Point { x, y },
                ..
            }) if name == "pos" && (*x - 10.0).abs() < 1e-6 && (*y - 20.0).abs() < 1e-6
        ));
        assert!(
            blocks
                .iter()
                .any(|b| matches!(b, TextBlock::Plain(s) if s == "Visible"))
        );
        assert!(
            blocks
                .iter()
                .any(|b| matches!(b, TextBlock::Plain(s) if s == "AlsoVisible"))
        );
    }

    #[test]
    fn malformed_clip_and_transform_commas_are_handled() {
        assert!(matches!(parse_tag_args("clip", "()"), TagArgs::Raw(_)));
        assert!(matches!(
            parse_tag_args("clip", "(0, m 0 0)"),
            TagArgs::Raw(_)
        ));
        assert!(matches!(parse_tag_args("clip", "(1,2,3)"), TagArgs::Raw(_)));
        let TagArgs::Transform { accel, items, .. } =
            parse_tag_args("t", r"(0,500,NaN,\fnArial, Bold)")
        else {
            panic!("expected transform");
        };
        assert!(accel.is_none());
        assert!(matches!(
            &items[0],
            OverrideItem::Tag(OverrideTag { name, raw_args, .. }) if name == "fn" && raw_args == "Arial, Bold"
        ));
    }
}
