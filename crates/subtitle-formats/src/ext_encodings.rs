//! Pure-Rust OEM/DOS single-byte (`IBM850..IBM864`), RFC 2152 (`UTF-7`), stateful ISO-2022
//! (`ISO-2022-KR`, `ISO-2022-CN`), and Korean `JOHAB` decoders and encoders supporting Aegisub's
//! full 58-entry charset dialog under `#![forbid(unsafe_code)]`.

use crate::SubtitleFormatError;
use encoding_rs::{EUC_KR, GBK};
use std::borrow::Cow;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtraEncoding {
    Utf7,
    Ibm850,
    Ibm852,
    Ibm855,
    Ibm857,
    Ibm862,
    Ibm864,
    Iso2022Kr,
    Iso2022Cn,
    Johab,
}

impl ExtraEncoding {
    #[must_use]
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        let t = label.trim();
        if t.eq_ignore_ascii_case("UTF-7") || t.eq_ignore_ascii_case("UTF7") {
            Some(Self::Utf7)
        } else if t.eq_ignore_ascii_case("IBM850")
            || t.eq_ignore_ascii_case("IBM-850")
            || t.eq_ignore_ascii_case("CP850")
        {
            Some(Self::Ibm850)
        } else if t.eq_ignore_ascii_case("IBM852")
            || t.eq_ignore_ascii_case("IBM-852")
            || t.eq_ignore_ascii_case("CP852")
        {
            Some(Self::Ibm852)
        } else if t.eq_ignore_ascii_case("IBM855")
            || t.eq_ignore_ascii_case("IBM-855")
            || t.eq_ignore_ascii_case("CP855")
        {
            Some(Self::Ibm855)
        } else if t.eq_ignore_ascii_case("IBM857")
            || t.eq_ignore_ascii_case("IBM-857")
            || t.eq_ignore_ascii_case("CP857")
        {
            Some(Self::Ibm857)
        } else if t.eq_ignore_ascii_case("IBM862")
            || t.eq_ignore_ascii_case("IBM-862")
            || t.eq_ignore_ascii_case("CP862")
        {
            Some(Self::Ibm862)
        } else if t.eq_ignore_ascii_case("IBM864")
            || t.eq_ignore_ascii_case("IBM-864")
            || t.eq_ignore_ascii_case("CP864")
        {
            Some(Self::Ibm864)
        } else if t.eq_ignore_ascii_case("ISO-2022-KR") {
            Some(Self::Iso2022Kr)
        } else if t.eq_ignore_ascii_case("ISO-2022-CN") {
            Some(Self::Iso2022Cn)
        } else if t.eq_ignore_ascii_case("JOHAB") || t.eq_ignore_ascii_case("CP1361") {
            Some(Self::Johab)
        } else {
            None
        }
    }

    #[must_use]
    pub(crate) const fn canonical_name(self) -> &'static str {
        match self {
            Self::Utf7 => "UTF-7",
            Self::Ibm850 => "IBM850",
            Self::Ibm852 => "IBM852",
            Self::Ibm855 => "IBM855",
            Self::Ibm857 => "IBM857",
            Self::Ibm862 => "IBM862",
            Self::Ibm864 => "IBM864",
            Self::Iso2022Kr => "ISO-2022-KR",
            Self::Iso2022Cn => "ISO-2022-CN",
            Self::Johab => "JOHAB",
        }
    }

    #[must_use]
    const fn single_byte_table(self) -> Option<&'static [u16; 128]> {
        match self {
            Self::Ibm850 => Some(&IBM850_UPPER),
            Self::Ibm852 => Some(&IBM852_UPPER),
            Self::Ibm855 => Some(&IBM855_UPPER),
            Self::Ibm857 => Some(&IBM857_UPPER),
            Self::Ibm862 => Some(&IBM862_UPPER),
            Self::Ibm864 => Some(&IBM864_UPPER),
            _ => None,
        }
    }
}

pub(crate) fn decode_extra(
    bytes: &[u8],
    enc: ExtraEncoding,
) -> (Cow<'_, str>, String, bool, Option<String>) {
    let name = enc.canonical_name().to_owned();
    if let Some(table) = enc.single_byte_table() {
        let (cow, had_err) = decode_oem_table(bytes, table);
        return (cow, name.clone(), false, warn_if_err(&name, had_err));
    }
    let (decoded, had_err) = match enc {
        ExtraEncoding::Utf7 => decode_utf7(bytes),
        ExtraEncoding::Iso2022Kr => decode_iso2022_kr(bytes),
        ExtraEncoding::Iso2022Cn => decode_iso2022_cn(bytes),
        ExtraEncoding::Johab => decode_johab(bytes),
        _ => unreachable!(),
    };
    (
        Cow::Owned(decoded),
        name.clone(),
        false,
        warn_if_err(&name, had_err),
    )
}

pub(crate) fn encode_extra(
    text: &str,
    enc: ExtraEncoding,
    allow_lossy: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    if let Some(table) = enc.single_byte_table() {
        return encode_oem_table(text, table, enc.canonical_name(), allow_lossy);
    }
    match enc {
        ExtraEncoding::Utf7 => Ok(encode_utf7(text)),
        ExtraEncoding::Iso2022Kr => encode_iso2022_kr(text, allow_lossy),
        ExtraEncoding::Iso2022Cn => encode_iso2022_cn(text, allow_lossy),
        ExtraEncoding::Johab => encode_johab(text, allow_lossy),
        _ => unreachable!(),
    }
}

fn warn_if_err(name: &str, had_errors: bool) -> Option<String> {
    had_errors
        .then(|| format!("encoding `{name}` contained invalid byte sequences replaced with U+FFFD"))
}

fn decode_oem_table<'a>(bytes: &'a [u8], table: &[u16; 128]) -> (Cow<'a, str>, bool) {
    if bytes.is_ascii() {
        return (
            Cow::Borrowed(std::str::from_utf8(bytes).unwrap_or("")),
            false,
        );
    }
    let mut out = String::with_capacity(bytes.len() * 2);
    let mut had_err = false;
    for &b in bytes {
        if b < 0x80 {
            out.push(char::from(b));
        } else {
            let cp = u32::from(table[usize::from(b - 0x80)]);
            if cp == 0xFFFD {
                had_err = true;
                out.push('\u{FFFD}');
            } else {
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
            }
        }
    }
    (Cow::Owned(out), had_err)
}

fn encode_oem_table(
    text: &str,
    table: &[u16; 128],
    name: &str,
    allow_lossy: bool,
) -> Result<Vec<u8>, SubtitleFormatError> {
    let mut out = Vec::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch as u8);
            continue;
        }
        let cp = ch as u32;
        let found = u16::try_from(cp)
            .ok()
            .filter(|&u| u != 0xFFFD)
            .and_then(|u| table.iter().position(|&v| v == u));
        if let Some(idx) = found {
            #[allow(clippy::cast_possible_truncation)]
            out.push((idx + 0x80) as u8);
        } else if allow_lossy {
            out.push(b'?');
        } else {
            return Err(SubtitleFormatError::UnmappableCharacters {
                encoding: name.to_owned(),
            });
        }
    }
    Ok(out)
}

#[inline]
const fn is_utf7_direct(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'\t'
                | b'\n'
                | b'\r'
                | b' '
                | b'\''
                | b'('
                | b')'
                | b','
                | b'-'
                | b'.'
                | b'/'
                | b':'
                | b'?'
        )
}

#[inline]
const fn b64_val(b: u8) -> Option<u8> {
    match b {
        b'A'..=b'Z' => Some(b - b'A'),
        b'a'..=b'z' => Some(b - b'a' + 26),
        b'0'..=b'9' => Some(b - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn decode_utf7(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut had_err = false;
    let mut i = 0usize;
    let mut pending_hi: Option<u16> = None;

    let flush_pending_hi = |out: &mut String, had_err: &mut bool, pending_hi: &mut Option<u16>| {
        if pending_hi.take().is_some() {
            *had_err = true;
            out.push('\u{FFFD}');
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b == b'+' {
            i += 1;
            if i < bytes.len() && bytes[i] == b'-' {
                flush_pending_hi(&mut out, &mut had_err, &mut pending_hi);
                out.push('+');
                i += 1;
                continue;
            }
            let start = i;
            let mut bits: u32 = 0;
            let mut nbits: u8 = 0;
            while i < bytes.len() {
                let Some(v) = b64_val(bytes[i]) else {
                    break;
                };
                bits = (bits << 6) | u32::from(v);
                nbits += 6;
                if nbits >= 16 {
                    nbits -= 16;
                    #[allow(clippy::cast_possible_truncation)]
                    let unit = (bits >> nbits) as u16;
                    bits &= (1u32 << nbits) - 1;
                    if let Some(hi) = pending_hi.take() {
                        if (0xDC00..=0xDFFF).contains(&unit) {
                            let cp = 0x10000
                                + ((u32::from(hi) - 0xD800) << 10)
                                + (u32::from(unit) - 0xDC00);
                            out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                        } else {
                            had_err = true;
                            out.push('\u{FFFD}');
                            if (0xD800..=0xDBFF).contains(&unit) {
                                pending_hi = Some(unit);
                            } else if let Some(ch) = char::from_u32(u32::from(unit)) {
                                out.push(ch);
                            } else {
                                out.push('\u{FFFD}');
                            }
                        }
                    } else if (0xD800..=0xDBFF).contains(&unit) {
                        pending_hi = Some(unit);
                    } else if let Some(ch) = char::from_u32(u32::from(unit)) {
                        out.push(ch);
                    } else {
                        had_err = true;
                        out.push('\u{FFFD}');
                    }
                }
                i += 1;
            }
            if i == start {
                had_err = true;
                out.push('\u{FFFD}');
            } else if nbits >= 6 || bits != 0 {
                had_err = true;
            }
            flush_pending_hi(&mut out, &mut had_err, &mut pending_hi);
            if i < bytes.len() && bytes[i] == b'-' {
                i += 1;
            }
        } else if b < 0x80 {
            flush_pending_hi(&mut out, &mut had_err, &mut pending_hi);
            out.push(char::from(b));
            i += 1;
        } else {
            flush_pending_hi(&mut out, &mut had_err, &mut pending_hi);
            had_err = true;
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    flush_pending_hi(&mut out, &mut had_err, &mut pending_hi);
    (out, had_err)
}

fn encode_utf7(text: &str) -> Vec<u8> {
    const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::with_capacity(text.len() * 2);
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '+' {
            out.extend_from_slice(b"+-");
            continue;
        }
        if ch.is_ascii() && is_utf7_direct(ch as u8) {
            out.push(ch as u8);
            continue;
        }
        // Encode run of non-direct chars as UTF-16BE modified Base64.
        out.push(b'+');
        let mut bits: u32 = 0;
        let mut nbits: u8 = 0;
        let mut push_u16 = |unit: u16| {
            bits = (bits << 16) | u32::from(unit);
            nbits += 16;
            while nbits >= 6 {
                nbits -= 6;
                out.push(B64[((bits >> nbits) & 0x3F) as usize]);
            }
        };
        let mut buf = [0u16; 2];
        for &u in &*ch.encode_utf16(&mut buf) {
            push_u16(u);
        }
        while let Some(&next) = chars.peek() {
            if next == '+' || (next.is_ascii() && is_utf7_direct(next as u8)) {
                break;
            }
            let _ = chars.next();
            for &u in &*next.encode_utf16(&mut buf) {
                push_u16(u);
            }
        }
        if nbits > 0 {
            out.push(B64[((bits << (6 - nbits)) & 0x3F) as usize]);
        }
        if let Some(&next) = chars.peek()
            && (next == '-' || (next.is_ascii() && b64_val(next as u8).is_some()))
        {
            out.push(b'-');
        } else if chars.peek().is_none() {
            out.push(b'-');
        }
    }
    out
}

fn decode_iso2022_kr(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut had_err = false;
    let mut so = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            if bytes[i..].starts_with(b"\x1B$)C") {
                i += 4;
                continue;
            }
            had_err = true;
            out.push('\u{FFFD}');
            i += 1;
        } else if b == 0x0E {
            so = true;
            i += 1;
        } else if b == 0x0F {
            so = false;
            i += 1;
        } else if b == b'\n' || b == b'\r' {
            so = false;
            out.push(char::from(b));
            i += 1;
        } else if so && (0x21..=0x7E).contains(&b) {
            if i + 1 < bytes.len() && (0x21..=0x7E).contains(&bytes[i + 1]) {
                let pair = [b | 0x80, bytes[i + 1] | 0x80];
                let (dec, _, pair_err) = EUC_KR.decode(&pair);
                had_err |= pair_err;
                out.push_str(&dec);
                i += 2;
            } else {
                had_err = true;
                out.push('\u{FFFD}');
                i += 1;
            }
        } else if b < 0x80 {
            out.push(char::from(b));
            i += 1;
        } else {
            had_err = true;
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    (out, had_err)
}

fn encode_iso2022_kr(text: &str, allow_lossy: bool) -> Result<Vec<u8>, SubtitleFormatError> {
    let mut out = Vec::with_capacity(text.len() * 2 + 8);
    let mut designated = false;
    let mut in_so = false;
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        if ch.is_ascii() {
            if in_so {
                out.push(0x0F);
                in_so = false;
            }
            out.push(ch as u8);
            continue;
        }
        let s = ch.encode_utf8(&mut buf);
        let (enc_bytes, _, err) = EUC_KR.encode(s);
        let valid_pair = !err
            && enc_bytes.len() == 2
            && (0xA1..=0xFE).contains(&enc_bytes[0])
            && (0xA1..=0xFE).contains(&enc_bytes[1]);
        if !valid_pair {
            if allow_lossy {
                if in_so {
                    out.push(0x0F);
                    in_so = false;
                }
                out.push(b'?');
                continue;
            }
            return Err(SubtitleFormatError::UnmappableCharacters {
                encoding: "ISO-2022-KR".to_owned(),
            });
        }
        if !designated {
            out.extend_from_slice(b"\x1B$)C");
            designated = true;
        }
        if !in_so {
            out.push(0x0E);
            in_so = true;
        }
        out.push(enc_bytes[0] & 0x7F);
        out.push(enc_bytes[1] & 0x7F);
    }
    if in_so {
        out.push(0x0F);
    }
    Ok(out)
}

fn decode_iso2022_cn(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut had_err = false;
    let mut so = false;
    let mut g1_is_gb = true;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1B {
            if bytes[i..].starts_with(b"\x1B$)A") {
                g1_is_gb = true;
                i += 4;
                continue;
            }
            if bytes[i..].starts_with(b"\x1B$)G") || bytes[i..].starts_with(b"\x1B$*H") {
                g1_is_gb = false;
                i += 4;
                continue;
            }
            if bytes[i..].starts_with(b"\x1BN") || bytes[i..].starts_with(b"\x1BO") {
                // SS2 / SS3 single-shift (CNS planes 2/3 unsupported in pure GBK).
                i += 2;
                if i + 1 < bytes.len() && (0x21..=0x7E).contains(&bytes[i]) {
                    i += 2;
                }
                had_err = true;
                out.push('\u{FFFD}');
                continue;
            }
            had_err = true;
            out.push('\u{FFFD}');
            i += 1;
        } else if b == 0x0E {
            so = true;
            i += 1;
        } else if b == 0x0F {
            so = false;
            i += 1;
        } else if b == b'\n' || b == b'\r' {
            so = false;
            out.push(char::from(b));
            i += 1;
        } else if so && (0x21..=0x7E).contains(&b) {
            if i + 1 < bytes.len() && (0x21..=0x7E).contains(&bytes[i + 1]) {
                if g1_is_gb {
                    let pair = [b | 0x80, bytes[i + 1] | 0x80];
                    let (dec, _, pair_err) = GBK.decode(&pair);
                    had_err |= pair_err;
                    out.push_str(&dec);
                } else {
                    had_err = true;
                    out.push('\u{FFFD}');
                }
                i += 2;
            } else {
                had_err = true;
                out.push('\u{FFFD}');
                i += 1;
            }
        } else if b < 0x80 {
            out.push(char::from(b));
            i += 1;
        } else {
            had_err = true;
            out.push('\u{FFFD}');
            i += 1;
        }
    }
    (out, had_err)
}

fn encode_iso2022_cn(text: &str, allow_lossy: bool) -> Result<Vec<u8>, SubtitleFormatError> {
    let mut out = Vec::with_capacity(text.len() * 2 + 8);
    let mut designated = false;
    let mut in_so = false;
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        if ch.is_ascii() {
            if in_so {
                out.push(0x0F);
                in_so = false;
            }
            out.push(ch as u8);
            continue;
        }
        let s = ch.encode_utf8(&mut buf);
        let (enc_bytes, _, err) = GBK.encode(s);
        let valid_pair = !err
            && enc_bytes.len() == 2
            && (0xA1..=0xF7).contains(&enc_bytes[0])
            && (0xA1..=0xFE).contains(&enc_bytes[1]);
        if !valid_pair {
            if allow_lossy {
                if in_so {
                    out.push(0x0F);
                    in_so = false;
                }
                out.push(b'?');
                continue;
            }
            return Err(SubtitleFormatError::UnmappableCharacters {
                encoding: "ISO-2022-CN".to_owned(),
            });
        }
        if !designated {
            out.extend_from_slice(b"\x1B$)A");
            designated = true;
        }
        if !in_so {
            out.push(0x0E);
            in_so = true;
        }
        out.push(enc_bytes[0] & 0x7F);
        out.push(enc_bytes[1] & 0x7F);
    }
    if in_so {
        out.push(0x0F);
    }
    Ok(out)
}

const JOHAB_L: [u8; 19] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20,
];
const JOHAB_V: [u8; 21] = [
    3, 4, 5, 6, 7, 10, 11, 12, 13, 14, 15, 18, 19, 20, 21, 22, 23, 26, 27, 28, 29,
];
const JOHAB_T: [u8; 28] = [
    1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29,
];

fn decode_johab(bytes: &[u8]) -> (String, bool) {
    let mut out = String::with_capacity(bytes.len());
    let mut had_err = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b1 = bytes[i];
        if b1 < 0x80 {
            out.push(char::from(b1));
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            had_err = true;
            out.push('\u{FFFD}');
            break;
        }
        let b2 = bytes[i + 1];
        if (0x84..=0xD3).contains(&b1) && ((0x41..=0x7E).contains(&b2) || b2 >= 0x81) {
            let w = (u16::from(b1) << 8) | u16::from(b2);
            #[allow(clippy::cast_possible_truncation)]
            let lc = ((w >> 10) & 0x1F) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let vc = ((w >> 5) & 0x1F) as u8;
            #[allow(clippy::cast_possible_truncation)]
            let tc = (w & 0x1F) as u8;
            if let (Some(li), Some(vi), Some(ti)) = (
                JOHAB_L.iter().position(|&x| x == lc),
                JOHAB_V.iter().position(|&x| x == vc),
                JOHAB_T.iter().position(|&x| x == tc),
            ) {
                let cp = 0xAC00 + u32::try_from((li * 21 + vi) * 28 + ti).unwrap_or(0);
                out.push(char::from_u32(cp).unwrap_or('\u{FFFD}'));
                i += 2;
                continue;
            }
        }
        if ((0xD9..=0xDE).contains(&b1) || (0xE0..=0xF9).contains(&b1))
            && ((0x31..=0x7E).contains(&b2) || (0x91..=0xFE).contains(&b2))
        {
            let base_row = if b1 <= 0xDE {
                0x21 + (b1 - 0xD9) * 2
            } else {
                0x4A + (b1 - 0xE0) * 2
            };
            let (kr_row, kr_col) = if b2 <= 0x7E {
                (base_row, b2 - 0x31 + 0x21)
            } else if b2 <= 0xA0 {
                (base_row, b2 - 0x91 + 0x4E + 0x21)
            } else {
                (base_row + 1, b2 - 0xA1 + 0x21)
            };
            let pair = [kr_row | 0x80, kr_col | 0x80];
            let (dec, _, err) = EUC_KR.decode(&pair);
            had_err |= err;
            out.push_str(&dec);
            i += 2;
            continue;
        }
        had_err = true;
        out.push('\u{FFFD}');
        i += 2;
    }
    (out, had_err)
}

fn encode_johab(text: &str, allow_lossy: bool) -> Result<Vec<u8>, SubtitleFormatError> {
    let mut out = Vec::with_capacity(text.len() * 2);
    let mut buf = [0u8; 4];
    for ch in text.chars() {
        if ch.is_ascii() {
            out.push(ch as u8);
            continue;
        }
        let cp = ch as u32;
        if (0xAC00..=0xD7A3).contains(&cp) {
            let idx = (cp - 0xAC00) as usize;
            let l = idx / (21 * 28);
            let v = (idx / 28) % 21;
            let t = idx % 28;
            let w = 0x8000u16
                | (u16::from(JOHAB_L[l]) << 10)
                | (u16::from(JOHAB_V[v]) << 5)
                | u16::from(JOHAB_T[t]);
            out.extend_from_slice(&w.to_be_bytes());
            continue;
        }
        let s = ch.encode_utf8(&mut buf);
        let (kr_bytes, _, err) = EUC_KR.encode(s);
        if !err
            && kr_bytes.len() == 2
            && (0xA1..=0xFD).contains(&kr_bytes[0])
            && (0xA1..=0xFE).contains(&kr_bytes[1])
        {
            let row = kr_bytes[0] & 0x7F;
            let col = kr_bytes[1] & 0x7F;
            if (0x21..=0x2C).contains(&row) || (0x4A..=0x7D).contains(&row) {
                let (base, off) = if row <= 0x2C {
                    (0xD9u8, row - 0x21)
                } else {
                    (0xE0u8, row - 0x4A)
                };
                let b1 = base + off / 2;
                let b2 = if off & 1 == 1 {
                    0xA1 + (col - 0x21)
                } else {
                    let c = col - 0x21;
                    if c < 0x4E {
                        0x31 + c
                    } else {
                        0x91 + (c - 0x4E)
                    }
                };
                out.push(b1);
                out.push(b2);
                continue;
            }
        }
        if allow_lossy {
            out.push(b'?');
        } else {
            return Err(SubtitleFormatError::UnmappableCharacters {
                encoding: "JOHAB".to_owned(),
            });
        }
    }
    Ok(out)
}

const IBM850_UPPER: [u16; 128] = [
    0x00C7, 0x00FC, 0x00E9, 0x00E2, 0x00E4, 0x00E0, 0x00E5, 0x00E7, 0x00EA, 0x00EB, 0x00E8, 0x00EF,
    0x00EE, 0x00EC, 0x00C4, 0x00C5, 0x00C9, 0x00E6, 0x00C6, 0x00F4, 0x00F6, 0x00F2, 0x00FB, 0x00F9,
    0x00FF, 0x00D6, 0x00DC, 0x00F8, 0x00A3, 0x00D8, 0x00D7, 0x0192, 0x00E1, 0x00ED, 0x00F3, 0x00FA,
    0x00F1, 0x00D1, 0x00AA, 0x00BA, 0x00BF, 0x00AE, 0x00AC, 0x00BD, 0x00BC, 0x00A1, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x00C1, 0x00C2, 0x00C0, 0x00A9, 0x2563, 0x2551, 0x2557,
    0x255D, 0x00A2, 0x00A5, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x00E3, 0x00C3,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x00A4, 0x00F0, 0x00D0, 0x00CA, 0x00CB,
    0x00C8, 0x0131, 0x00CD, 0x00CE, 0x00CF, 0x2518, 0x250C, 0x2588, 0x2584, 0x00A6, 0x00CC, 0x2580,
    0x00D3, 0x00DF, 0x00D4, 0x00D2, 0x00F5, 0x00D5, 0x00B5, 0x00FE, 0x00DE, 0x00DA, 0x00DB, 0x00D9,
    0x00FD, 0x00DD, 0x00AF, 0x00B4, 0x00AD, 0x00B1, 0x2017, 0x00BE, 0x00B6, 0x00A7, 0x00F7, 0x00B8,
    0x00B0, 0x00A8, 0x00B7, 0x00B9, 0x00B3, 0x00B2, 0x25A0, 0x00A0,
];

const IBM852_UPPER: [u16; 128] = [
    0x00C7, 0x00FC, 0x00E9, 0x00E2, 0x00E4, 0x016F, 0x0107, 0x00E7, 0x0142, 0x00EB, 0x0150, 0x0151,
    0x00EE, 0x0179, 0x00C4, 0x0106, 0x00C9, 0x0139, 0x013A, 0x00F4, 0x00F6, 0x013D, 0x013E, 0x015A,
    0x015B, 0x00D6, 0x00DC, 0x0164, 0x0165, 0x0141, 0x00D7, 0x010D, 0x00E1, 0x00ED, 0x00F3, 0x00FA,
    0x0104, 0x0105, 0x017D, 0x017E, 0x0118, 0x0119, 0x00AC, 0x017A, 0x010C, 0x015F, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x00C1, 0x00C2, 0x011A, 0x015E, 0x2563, 0x2551, 0x2557,
    0x255D, 0x017B, 0x017C, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x0102, 0x0103,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x00A4, 0x0111, 0x0110, 0x010E, 0x00CB,
    0x010F, 0x0147, 0x00CD, 0x00CE, 0x011B, 0x2518, 0x250C, 0x2588, 0x2584, 0x0162, 0x016E, 0x2580,
    0x00D3, 0x00DF, 0x00D4, 0x0143, 0x0144, 0x0148, 0x0160, 0x0161, 0x0154, 0x00DA, 0x0155, 0x0170,
    0x00FD, 0x00DD, 0x0163, 0x00B4, 0x00AD, 0x02DD, 0x02DB, 0x02C7, 0x02D8, 0x00A7, 0x00F7, 0x00B8,
    0x00B0, 0x00A8, 0x02D9, 0x0171, 0x0158, 0x0159, 0x25A0, 0x00A0,
];

const IBM855_UPPER: [u16; 128] = [
    0x0452, 0x0402, 0x0453, 0x0403, 0x0451, 0x0401, 0x0454, 0x0404, 0x0455, 0x0405, 0x0456, 0x0406,
    0x0457, 0x0407, 0x0458, 0x0408, 0x0459, 0x0409, 0x045A, 0x040A, 0x045B, 0x040B, 0x045C, 0x040C,
    0x045E, 0x040E, 0x045F, 0x040F, 0x044E, 0x042E, 0x044A, 0x042A, 0x0430, 0x0410, 0x0431, 0x0411,
    0x0446, 0x0426, 0x0434, 0x0414, 0x0435, 0x0415, 0x0444, 0x0424, 0x0433, 0x0413, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x0445, 0x0425, 0x0438, 0x0418, 0x2563, 0x2551, 0x2557,
    0x255D, 0x0439, 0x0419, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x043A, 0x041A,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x00A4, 0x043B, 0x041B, 0x043C, 0x041C,
    0x043D, 0x041D, 0x043E, 0x041E, 0x043F, 0x2518, 0x250C, 0x2588, 0x2584, 0x041F, 0x044F, 0x2580,
    0x042F, 0x0440, 0x0420, 0x0441, 0x0421, 0x0442, 0x0422, 0x0443, 0x0423, 0x0436, 0x0416, 0x0432,
    0x0412, 0x044C, 0x042C, 0x2116, 0x00AD, 0x044B, 0x042B, 0x0437, 0x0417, 0x0448, 0x0428, 0x044D,
    0x042D, 0x0449, 0x0429, 0x0447, 0x0427, 0x00A7, 0x25A0, 0x00A0,
];

const IBM857_UPPER: [u16; 128] = [
    0x00C7, 0x00FC, 0x00E9, 0x00E2, 0x00E4, 0x00E0, 0x00E5, 0x00E7, 0x00EA, 0x00EB, 0x00E8, 0x00EF,
    0x00EE, 0x0131, 0x00C4, 0x00C5, 0x00C9, 0x00E6, 0x00C6, 0x00F4, 0x00F6, 0x00F2, 0x00FB, 0x00F9,
    0x0130, 0x00D6, 0x00DC, 0x00F8, 0x00A3, 0x00D8, 0x015E, 0x015F, 0x00E1, 0x00ED, 0x00F3, 0x00FA,
    0x00F1, 0x00D1, 0x011E, 0x011F, 0x00BF, 0x00AE, 0x00AC, 0x00BD, 0x00BC, 0x00A1, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x00C1, 0x00C2, 0x00C0, 0x00A9, 0x2563, 0x2551, 0x2557,
    0x255D, 0x00A2, 0x00A5, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x00E3, 0x00C3,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x00A4, 0x00BA, 0x00AA, 0x00CA, 0x00CB,
    0x00C8, 0xFFFD, 0x00CD, 0x00CE, 0x00CF, 0x2518, 0x250C, 0x2588, 0x2584, 0x00A6, 0x00CC, 0x2580,
    0x00D3, 0x00DF, 0x00D4, 0x00D2, 0x00F5, 0x00D5, 0x00B5, 0xFFFD, 0x00D7, 0x00DA, 0x00DB, 0x00D9,
    0x00EC, 0x00FF, 0x00AF, 0x00B4, 0x00AD, 0x00B1, 0xFFFD, 0x00BE, 0x00B6, 0x00A7, 0x00F7, 0x00B8,
    0x00B0, 0x00A8, 0x00B7, 0x00B9, 0x00B3, 0x00B2, 0x25A0, 0x00A0,
];

const IBM862_UPPER: [u16; 128] = [
    0x05D0, 0x05D1, 0x05D2, 0x05D3, 0x05D4, 0x05D5, 0x05D6, 0x05D7, 0x05D8, 0x05D9, 0x05DA, 0x05DB,
    0x05DC, 0x05DD, 0x05DE, 0x05DF, 0x05E0, 0x05E1, 0x05E2, 0x05E3, 0x05E4, 0x05E5, 0x05E6, 0x05E7,
    0x05E8, 0x05E9, 0x05EA, 0x00A2, 0x00A3, 0x00A5, 0x20A7, 0x0192, 0x00E1, 0x00ED, 0x00F3, 0x00FA,
    0x00F1, 0x00D1, 0x00AA, 0x00BA, 0x00BF, 0x2310, 0x00AC, 0x00BD, 0x00BC, 0x00A1, 0x00AB, 0x00BB,
    0x2591, 0x2592, 0x2593, 0x2502, 0x2524, 0x2561, 0x2562, 0x2556, 0x2555, 0x2563, 0x2551, 0x2557,
    0x255D, 0x255C, 0x255B, 0x2510, 0x2514, 0x2534, 0x252C, 0x251C, 0x2500, 0x253C, 0x255E, 0x255F,
    0x255A, 0x2554, 0x2569, 0x2566, 0x2560, 0x2550, 0x256C, 0x2567, 0x2568, 0x2564, 0x2565, 0x2559,
    0x2558, 0x2552, 0x2553, 0x256B, 0x256A, 0x2518, 0x250C, 0x2588, 0x2584, 0x258C, 0x2590, 0x2580,
    0x03B1, 0x00DF, 0x0393, 0x03C0, 0x03A3, 0x03C3, 0x00B5, 0x03C4, 0x03A6, 0x0398, 0x03A9, 0x03B4,
    0x221E, 0x03C6, 0x03B5, 0x2229, 0x2261, 0x00B1, 0x2265, 0x2264, 0x2320, 0x2321, 0x00F7, 0x2248,
    0x00B0, 0x2219, 0x00B7, 0x221A, 0x207F, 0x00B2, 0x25A0, 0x00A0,
];

const IBM864_UPPER: [u16; 128] = [
    0x00B0, 0x00B7, 0x2219, 0x221A, 0x2592, 0x2500, 0x2502, 0x253C, 0x2524, 0x252C, 0x251C, 0x2534,
    0x2510, 0x250C, 0x2514, 0x2518, 0x03B2, 0x221E, 0x03C6, 0x00B1, 0x00BD, 0x00BC, 0x2248, 0x00AB,
    0x00BB, 0xFEF7, 0xFEF8, 0xFFFD, 0xFFFD, 0xFEFB, 0xFEFC, 0xFFFD, 0x00A0, 0x00AD, 0xFE82, 0x00A3,
    0x00A4, 0xFE84, 0xFFFD, 0xFFFD, 0xFE8E, 0xFE8F, 0xFE95, 0xFE99, 0x060C, 0xFE9D, 0xFEA1, 0xFEA5,
    0x0660, 0x0661, 0x0662, 0x0663, 0x0664, 0x0665, 0x0666, 0x0667, 0x0668, 0x0669, 0xFED1, 0x061B,
    0xFEB1, 0xFEB5, 0xFEB9, 0x061F, 0x00A2, 0xFE80, 0xFE81, 0xFE83, 0xFE85, 0xFECA, 0xFE8B, 0xFE8D,
    0xFE91, 0xFE93, 0xFE97, 0xFE9B, 0xFE9F, 0xFEA3, 0xFEA7, 0xFEA9, 0xFEAB, 0xFEAD, 0xFEAF, 0xFEB3,
    0xFEB7, 0xFEBB, 0xFEBF, 0xFEC1, 0xFEC5, 0xFECB, 0xFECF, 0x00A6, 0x00AC, 0x00F7, 0x00D7, 0xFEC9,
    0x0640, 0xFED3, 0xFED7, 0xFEDB, 0xFEDF, 0xFEE3, 0xFEE7, 0xFEEB, 0xFEED, 0xFEEF, 0xFEF3, 0xFEBD,
    0xFECC, 0xFECE, 0xFECD, 0xFEE1, 0xFE7D, 0x0651, 0xFEE5, 0xFEE9, 0xFEEC, 0xFEF0, 0xFEF2, 0xFED0,
    0xFED5, 0xFEF5, 0xFEF6, 0xFEDD, 0xFED9, 0xFEF1, 0x25A0, 0xFFFD,
];
