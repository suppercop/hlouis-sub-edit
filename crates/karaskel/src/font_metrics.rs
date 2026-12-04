//! Real TrueType / OpenType font metrics [`TextExtents`] provider matching Aegisub 3.5.1's
//! `aegisub.text_extents(style, text)` (`head` / `hhea` / `OS/2` / `cmap` / `hmtx`).
//!
//! Pure Rust (`#![forbid(unsafe_code)]`, zero external font dependencies) so both the desktop app
//! and cross-platform golden tests measure real glyph advance widths and vertical metrics through
//! the exact same [`FontTextExtents`] implementation.

use ass_core::AssStyle;
use std::collections::HashMap;
use std::path::Path;

use crate::{TextExtents, TextMetric};

/// Parsed TrueType / OpenType horizontal and vertical metrics for a single font face.
#[derive(Debug, Clone)]
pub struct FontFaceMetrics {
    units_per_em: u16,
    ascent: i32,
    descent: i32,
    ext_lead: i32,
    advances: Vec<u16>,
    last_advance: u16,
    cmap_fmt4: Vec<Fmt4Segment>,
    cmap_fmt4_glyph_ids: Vec<u16>,
    cmap_fmt12: Vec<Fmt12Group>,
}

#[derive(Debug, Clone, Copy)]
struct Fmt4Segment {
    start_code: u16,
    end_code: u16,
    id_delta: i16,
    id_range_offset_words: u16,
    seg_index: usize,
    seg_count: usize,
}

#[derive(Debug, Clone, Copy)]
struct Fmt12Group {
    start_char: u32,
    end_char: u32,
    start_glyph: u32,
}

#[inline]
fn read_u16_be(data: &[u8], off: usize) -> Option<u16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(u16::from_be_bytes([b[0], b[1]]))
}

#[inline]
fn read_i16_be(data: &[u8], off: usize) -> Option<i16> {
    let b = data.get(off..off.checked_add(2)?)?;
    Some(i16::from_be_bytes([b[0], b[1]]))
}

#[inline]
fn read_u32_be(data: &[u8], off: usize) -> Option<u32> {
    let b = data.get(off..off.checked_add(4)?)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

impl FontFaceMetrics {
    /// Parses a TrueType (`.ttf`) or OpenType (`.otf`) font binary from memory.
    ///
    /// Returns `None` if required tables (`head`, `hhea`, `hmtx`, `cmap`) are missing or malformed.
    #[must_use]
    pub fn from_bytes(data: &[u8]) -> Option<Self> {
        // Support TTC collections by reading the first face offset.
        let sfnt_offset = if data.get(0..4) == Some(b"ttcf") {
            let num_fonts = read_u32_be(data, 8)?;
            if num_fonts == 0 {
                return None;
            }
            usize::try_from(read_u32_be(data, 12)?).ok()?
        } else {
            0
        };

        let num_tables = usize::from(read_u16_be(data, sfnt_offset.checked_add(4)?)?);
        let dir_start = sfnt_offset.checked_add(12)?;

        let mut head_tbl: Option<&[u8]> = None;
        let mut hhea_tbl: Option<&[u8]> = None;
        let mut os2_tbl: Option<&[u8]> = None;
        let mut hmtx_tbl: Option<&[u8]> = None;
        let mut cmap_tbl: Option<&[u8]> = None;

        for i in 0..num_tables {
            let rec = dir_start.checked_add(i.checked_mul(16)?)?;
            let tag = data.get(rec..rec.checked_add(4)?)?;
            let offset = usize::try_from(read_u32_be(data, rec.checked_add(8)?)?).ok()?;
            let length = usize::try_from(read_u32_be(data, rec.checked_add(12)?)?).ok()?;
            let slice = data.get(offset..offset.checked_add(length)?)?;
            match tag {
                b"head" => head_tbl = Some(slice),
                b"hhea" => hhea_tbl = Some(slice),
                b"OS/2" => os2_tbl = Some(slice),
                b"hmtx" => hmtx_tbl = Some(slice),
                b"cmap" => cmap_tbl = Some(slice),
                _ => {}
            }
        }

        let head = head_tbl?;
        let hhea = hhea_tbl?;
        let hmtx = hmtx_tbl?;
        let cmap = cmap_tbl?;

        let units_per_em = read_u16_be(head, 18)?;
        if units_per_em == 0 {
            return None;
        }

        let hhea_asc = i32::from(read_i16_be(hhea, 4)?);
        let hhea_desc = i32::from(read_i16_be(hhea, 6)?); // negative in OpenType
        let hhea_gap = i32::from(read_i16_be(hhea, 8)?);
        let num_hmetrics = usize::from(read_u16_be(hhea, 34)?);
        if num_hmetrics == 0 {
            return None;
        }

        // Match Windows GDI / Aegisub `GetTextMetrics`: prefer `OS/2` usWinAscent / usWinDescent
        // when non-zero, falling back to `hhea` ascent / -descent.
        let (ascent, descent, ext_lead) = if let Some(os2) = os2_tbl
            && os2.len() >= 78
        {
            let win_asc = i32::from(read_u16_be(os2, 74)?);
            let win_desc = i32::from(read_u16_be(os2, 76)?);
            if win_asc > 0 || win_desc > 0 {
                let hhea_total = hhea_asc - hhea_desc + hhea_gap;
                let win_total = win_asc + win_desc;
                (win_asc, win_desc, (hhea_total - win_total).max(0))
            } else {
                (hhea_asc, (-hhea_desc).max(0), hhea_gap.max(0))
            }
        } else {
            (hhea_asc, (-hhea_desc).max(0), hhea_gap.max(0))
        };

        let mut advances = Vec::with_capacity(num_hmetrics);
        for i in 0..num_hmetrics {
            let off = i.checked_mul(4)?;
            advances.push(read_u16_be(hmtx, off)?);
        }
        let last_advance = advances.last().copied().unwrap_or(0);

        let (cmap_fmt4, cmap_fmt4_glyph_ids, cmap_fmt12) = parse_cmap(cmap)?;

        Some(Self {
            units_per_em,
            ascent,
            descent,
            ext_lead,
            advances,
            last_advance,
            cmap_fmt4,
            cmap_fmt4_glyph_ids,
            cmap_fmt12,
        })
    }

    /// Units per em from the font's `head` table.
    #[inline]
    #[must_use]
    pub const fn units_per_em(&self) -> u16 {
        self.units_per_em
    }

    /// Vertical ascent in font design units (GDI `tmAscent` / `usWinAscent`).
    #[inline]
    #[must_use]
    pub const fn ascent_units(&self) -> i32 {
        self.ascent
    }

    /// Vertical descent in font design units (GDI `tmDescent` / `usWinDescent`).
    #[inline]
    #[must_use]
    pub const fn descent_units(&self) -> i32 {
        self.descent
    }

    /// External leading in font design units (GDI `tmExternalLeading`).
    #[inline]
    #[must_use]
    pub const fn ext_lead_units(&self) -> i32 {
        self.ext_lead
    }

    /// Resolves Unicode scalar `ch` to its glyph ID (`0` = `.notdef`).
    #[must_use]
    pub fn glyph_id(&self, ch: char) -> u16 {
        let cp = ch as u32;
        if !self.cmap_fmt12.is_empty() {
            let idx = self.cmap_fmt12.partition_point(|g| g.end_char < cp);
            if let Some(g) = self.cmap_fmt12.get(idx)
                && cp >= g.start_char
                && cp <= g.end_char
            {
                let gid = g.start_glyph.saturating_add(cp - g.start_char);
                return u16::try_from(gid).unwrap_or(0);
            }
        }
        if let Ok(cp16) = u16::try_from(cp)
            && !self.cmap_fmt4.is_empty()
        {
            let idx = self.cmap_fmt4.partition_point(|s| s.end_code < cp16);
            if let Some(seg) = self.cmap_fmt4.get(idx)
                && cp16 >= seg.start_code
                && cp16 <= seg.end_code
            {
                if seg.id_range_offset_words == 0 {
                    return cp16.wrapping_add(seg.id_delta.cast_unsigned());
                }
                let offset_in_glyph_ids = usize::from(seg.id_range_offset_words)
                    .checked_sub(seg.seg_count.saturating_sub(seg.seg_index))
                    .and_then(|base| base.checked_add(usize::from(cp16 - seg.start_code)));
                if let Some(gi) = offset_in_glyph_ids
                    && let Some(&raw_gid) = self.cmap_fmt4_glyph_ids.get(gi)
                {
                    if raw_gid == 0 {
                        return 0;
                    }
                    return raw_gid.wrapping_add(seg.id_delta.cast_unsigned());
                }
            }
        }
        0
    }

    /// Returns the horizontal advance width of `ch` in font design units.
    #[inline]
    #[must_use]
    pub fn advance_units(&self, ch: char) -> u16 {
        let gid = usize::from(self.glyph_id(ch));
        self.advances.get(gid).copied().unwrap_or(self.last_advance)
    }

    /// Computes [`TextMetric`] for `text` under `style` using this face's real font tables.
    #[must_use]
    pub fn measure(&self, style: &AssStyle, text: &str) -> TextMetric {
        let fontsize = style.fontsize().max(1.0);
        let cell_units = self.ascent + self.descent;
        let scale_em = if cell_units > 0 {
            fontsize / f64::from(cell_units)
        } else {
            fontsize / f64::from(self.units_per_em)
        };
        let scale_x = style.scale_x() / 100.0;
        let scale_y = style.scale_y() / 100.0;
        let spacing = style.spacing();

        let mut advance_sum = 0u64;
        let mut char_count = 0u64;
        for ch in text.chars() {
            advance_sum += u64::from(self.advance_units(ch));
            char_count += 1;
        }
        let width = ((advance_sum as f64) * scale_em + (char_count as f64) * spacing) * scale_x;
        let height = f64::from(self.ascent + self.descent) * scale_em * scale_y;
        let descent = f64::from(self.descent) * scale_em * scale_y;
        let ext_lead = f64::from(self.ext_lead) * scale_em * scale_y;
        TextMetric {
            width,
            height,
            descent,
            ext_lead,
        }
    }
}

fn parse_cmap(cmap: &[u8]) -> Option<(Vec<Fmt4Segment>, Vec<u16>, Vec<Fmt12Group>)> {
    let num_tables = usize::from(read_u16_be(cmap, 2)?);
    let mut best_fmt4: Option<usize> = None;
    let mut best_fmt12: Option<usize> = None;

    for i in 0..num_tables {
        let rec = 4usize.checked_add(i.checked_mul(8)?)?;
        let platform = read_u16_be(cmap, rec)?;
        let encoding = read_u16_be(cmap, rec + 2)?;
        let sub_off = usize::try_from(read_u32_be(cmap, rec + 4)?).ok()?;
        let format = read_u16_be(cmap, sub_off)?;
        let is_unicode = platform == 0 || (platform == 3 && (encoding == 1 || encoding == 10));
        if !is_unicode {
            continue;
        }
        if format == 12 {
            best_fmt12 = Some(sub_off);
        } else if format == 4 && best_fmt4.is_none() {
            best_fmt4 = Some(sub_off);
        }
    }

    let mut fmt4_segs = Vec::new();
    let mut fmt4_gids = Vec::new();
    if let Some(off) = best_fmt4
        && let Some(sub) = cmap.get(off..)
        && sub.len() >= 16
    {
        let length = usize::from(read_u16_be(sub, 2).unwrap_or(0)).min(sub.len());
        let seg_count = usize::from(read_u16_be(sub, 6).unwrap_or(0)) / 2;
        let end_off = 14usize;
        let start_off = end_off + seg_count * 2 + 2;
        let delta_off = start_off + seg_count * 2;
        let range_off = delta_off + seg_count * 2;
        let gids_off = range_off + seg_count * 2;
        if gids_off <= length {
            fmt4_segs.reserve(seg_count);
            for s in 0..seg_count {
                let Some(end_code) = read_u16_be(sub, end_off + s * 2) else {
                    break;
                };
                let Some(start_code) = read_u16_be(sub, start_off + s * 2) else {
                    break;
                };
                let Some(id_delta) = read_i16_be(sub, delta_off + s * 2) else {
                    break;
                };
                let Some(id_range_offset_bytes) = read_u16_be(sub, range_off + s * 2) else {
                    break;
                };
                fmt4_segs.push(Fmt4Segment {
                    start_code,
                    end_code,
                    id_delta,
                    id_range_offset_words: id_range_offset_bytes / 2,
                    seg_index: s,
                    seg_count,
                });
            }
            let gids_count = (length - gids_off) / 2;
            fmt4_gids.reserve(gids_count);
            for g in 0..gids_count {
                if let Some(gid) = read_u16_be(sub, gids_off + g * 2) {
                    fmt4_gids.push(gid);
                }
            }
        }
    }

    let mut fmt12_groups = Vec::new();
    if let Some(off) = best_fmt12
        && let Some(sub) = cmap.get(off..)
        && sub.len() >= 16
    {
        let n_groups = usize::try_from(read_u32_be(sub, 12).unwrap_or(0)).unwrap_or(0);
        let max_groups = (sub.len() - 16) / 12;
        let count = n_groups.min(max_groups);
        fmt12_groups.reserve(count);
        for g in 0..count {
            let base = 16 + g * 12;
            let Some(start_char) = read_u32_be(sub, base) else {
                break;
            };
            let Some(end_char) = read_u32_be(sub, base + 4) else {
                break;
            };
            let Some(start_glyph) = read_u32_be(sub, base + 8) else {
                break;
            };
            fmt12_groups.push(Fmt12Group {
                start_char,
                end_char,
                start_glyph,
            });
        }
    }

    if fmt4_segs.is_empty() && fmt12_groups.is_empty() {
        return None;
    }
    Some((fmt4_segs, fmt4_gids, fmt12_groups))
}

/// Real TrueType/OpenType [`TextExtents`] provider keyed by case-insensitive font family name,
/// with an optional default face and heuristic fallback when a requested font is unavailable.
#[derive(Debug, Clone, Default)]
pub struct FontTextExtents {
    faces: HashMap<String, FontFaceMetrics>,
    default_face: Option<FontFaceMetrics>,
}

impl FontTextExtents {
    /// Creates an empty provider (falls back to heuristic metrics until faces are registered).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a parsed TrueType/OpenType font face under `family_name` (case-insensitive).
    pub fn register_face(&mut self, family_name: &str, face: FontFaceMetrics) {
        self.faces.insert(family_name.to_ascii_lowercase(), face);
    }

    /// Parses `bytes` and registers the face under `family_name`. Returns `true` on success.
    pub fn register_bytes(&mut self, family_name: &str, bytes: &[u8]) -> bool {
        let Some(face) = FontFaceMetrics::from_bytes(bytes) else {
            return false;
        };
        self.register_face(family_name, face);
        true
    }

    /// Reads a `.ttf`/`.otf` file from disk and registers it under `family_name`.
    pub fn register_file(&mut self, family_name: &str, path: &Path) -> bool {
        let Ok(bytes) = std::fs::read(path) else {
            return false;
        };
        self.register_bytes(family_name, &bytes)
    }

    /// Sets a default real font face used when a style's `fontname` is not explicitly registered.
    pub fn set_default_face(&mut self, face: FontFaceMetrics) {
        self.default_face = Some(face);
    }

    /// Looks up the registered face for `family_name` (case-insensitive), or returns the default face.
    #[must_use]
    pub fn face_for(&self, family_name: &str) -> Option<&FontFaceMetrics> {
        let key = family_name
            .trim()
            .trim_start_matches('@')
            .to_ascii_lowercase();
        self.faces.get(&key).or(self.default_face.as_ref())
    }
}

impl TextExtents for FontTextExtents {
    fn extents(&self, style: &AssStyle, text: &str) -> TextMetric {
        if let Some(face) = self.face_for(style.fontname()) {
            return face.measure(style, text);
        }
        let base_h = style.fontsize().max(1.0);
        let scale_x = style.scale_x() / 100.0;
        let scale_y = style.scale_y() / 100.0;
        let n = text.chars().count() as f64;
        let w = (n * base_h * 0.55 + n * style.spacing()) * scale_x;
        TextMetric {
            width: w,
            height: base_h * scale_y,
            descent: base_h * scale_y * 0.2,
            ext_lead: 0.0,
        }
    }
}
