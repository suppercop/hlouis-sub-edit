//! Optional, privacy-respecting update checker against the GitHub Releases API of
//! `suppercop/hlouis-sub-edit`, with strict opt-in gating, timeout/offline safety, injectable
//! HTTP transport for deterministic testing, and an egui release-notes viewer.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use egui::{ScrollArea, Ui};
use i18n_catalog::Catalog;
use serde::Deserialize;
use std::fmt;
use std::time::Duration;
use thiserror::Error;

/// Canonical GitHub Releases endpoint for `suppercop/hlouis-sub-edit`.
pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/suppercop/hlouis-sub-edit/releases/latest";

/// Paginated GitHub Releases list endpoint used to skip non-semver/helper release tags
/// (e.g. `native-deps-v2`) when checking for application updates.
pub const RELEASES_LIST_API_URL: &str =
    "https://api.github.com/repos/suppercop/hlouis-sub-edit/releases?per_page=20";

const ALLOWED_RELEASE_URL_PREFIX: &[u8] = b"https://github.com/suppercop/hlouis-sub-edit/";

#[inline(always)]
#[allow(clippy::inline_always)]
fn is_valid_release_html_url(url: &str) -> bool {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const LE_SPACE: u64 = 0x2121_2121_2121_2121;
    const DEL: u64 = 0x7F7F_7F7F_7F7F_7F7F;

    let Some(rest) = url.as_bytes().strip_prefix(ALLOWED_RELEASE_URL_PREFIX) else {
        return false;
    };
    let Some(after_rel) = rest.strip_prefix(b"releases/") else {
        return false;
    };
    if after_rel.is_empty()
        || after_rel.windows(2).any(|w| w == b"..")
        || after_rel
            .iter()
            .any(|&b| matches!(b, b'?' | b'#' | b'@' | b'\\'))
    {
        return false;
    }
    let (chunks, rem) = after_rel.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        let ctrl_or_space = w.wrapping_sub(LE_SPACE) & !w & HI;
        let del = (w ^ DEL).wrapping_sub(LO) & !(w ^ DEL) & HI;
        if (ctrl_or_space | del) != 0 {
            return false;
        }
    }
    !rem.iter().any(|&b| b <= b' ' || b == 0x7f)
}

/// Default network timeout for update checks.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Minimal `SemVer` (`major.minor.patch`) parsed with zero heap allocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct SemVer {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

/// Zero-allocation `SemVer` including whether the tag carried a `-prerelease` suffix so callers
/// can distinguish `1.0.0-rc.1 < 1.0.0`.
///
/// For full `SemVer` 2.0.0 identifier-by-identifier pre-release precedence (`alpha.1 < beta.1`,
/// numeric vs alphanumeric identifiers), use [`SemVerFull`] and [`check_for_updates_full`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVerWithPre {
    pub core: SemVer,
    pub is_prerelease: bool,
}

impl SemVerWithPre {
    /// Constructs a stable [`SemVerWithPre`] without needing a raw struct literal.
    #[inline]
    #[must_use]
    pub const fn stable(core: SemVer) -> Self {
        Self {
            core,
            is_prerelease: false,
        }
    }
}

/// Zero-allocation, stack-stored `SemVer` 2.0.0 pre-release tag (up to 64 ASCII bytes, excluding `-`
/// and `+build`).
#[derive(Clone, Copy)]
pub struct PreRelease {
    len: u8,
    bytes: [u8; 64],
}

impl PreRelease {
    /// Parses a validated dot-separated `SemVer` 2.0.0 pre-release tag without heap allocation.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let b = raw.as_bytes();
        if b.is_empty() || b.len() > 64 {
            return None;
        }
        for part in raw.split('.') {
            if part.is_empty() || !part.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
                return None;
            }
            // SemVer 2.0.0 Section 9: numeric pre-release identifiers MUST NOT include leading zeros.
            if part.bytes().all(|c| c.is_ascii_digit()) && part.len() > 1 && part.starts_with('0') {
                return None;
            }
        }
        let mut buf = [0u8; 64];
        buf[..b.len()].copy_from_slice(b);
        u8::try_from(b.len())
            .ok()
            .map(|len| Self { len, bytes: buf })
    }

    /// Borrowed pre-release tag slice (without leading `-`).
    #[inline]
    #[must_use]
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.len)]).unwrap_or("")
    }
}

impl PartialEq for PreRelease {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl Eq for PreRelease {}

impl fmt::Debug for PreRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PreRelease").field(&self.as_str()).finish()
    }
}

impl fmt::Display for PreRelease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn cmp_prerelease_segment(a: &str, b: &str) -> std::cmp::Ordering {
    let a_num = a.bytes().all(|c| c.is_ascii_digit());
    let b_num = b.bytes().all(|c| c.is_ascii_digit());
    match (a_num, b_num) {
        (true, true) => a.len().cmp(&b.len()).then_with(|| a.cmp(b)),
        // SemVer 2.0.0 Section 11.4.3: numeric identifiers always have lower precedence than
        // non-numeric identifiers.
        (true, false) => std::cmp::Ordering::Less,
        (false, true) => std::cmp::Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

impl Ord for PreRelease {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let mut it_a = self.as_str().split('.');
        let mut it_b = other.as_str().split('.');
        loop {
            match (it_a.next(), it_b.next()) {
                (Some(sa), Some(sb)) => {
                    let ord = cmp_prerelease_segment(sa, sb);
                    if ord != std::cmp::Ordering::Equal {
                        return ord;
                    }
                }
                (None, Some(_)) => return std::cmp::Ordering::Less,
                (Some(_), None) => return std::cmp::Ordering::Greater,
                (None, None) => return std::cmp::Ordering::Equal,
            }
        }
    }
}

impl PartialOrd for PreRelease {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Full zero-allocation `SemVer` 2.0.0 (`major.minor.patch[-prerelease]`) preserving exact
/// pre-release identifiers for precedence comparison (`1.0.0-alpha.1 < 1.0.0-beta.1 < 1.0.0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVerFull {
    pub core: SemVer,
    pub pre: Option<PreRelease>,
}

impl SemVerFull {
    /// Parses `raw` per `SemVer` 2.0.0 (`v` prefix allowed, `+build` metadata ignored in ordering).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let no_v = trimmed
            .strip_prefix('v')
            .or_else(|| trimmed.strip_prefix('V'))
            .unwrap_or(trimmed);
        let no_build = match no_v.split_once('+') {
            Some((before_plus, build)) => {
                if build.is_empty()
                    || build.split('.').any(|seg| {
                        seg.is_empty()
                            || !seg.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
                    })
                {
                    return None;
                }
                before_plus
            }
            None => no_v,
        };
        let (core_str, pre) = match no_build.split_once('-') {
            Some((c, p)) => (c, Some(PreRelease::parse(p)?)),
            None => (no_build, None),
        };
        let mut parts = core_str.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts.next()?.parse::<u32>().ok()?;
        let patch = match parts.next() {
            Some(p) => p.parse::<u32>().ok()?,
            None => 0,
        };
        if parts.next().is_some() {
            return None;
        }
        Some(Self {
            core: SemVer {
                major,
                minor,
                patch,
            },
            pre,
        })
    }

    /// Converts to compact [`SemVerWithPre`] compatibility view.
    #[inline]
    #[must_use]
    pub const fn to_semver_with_pre(self) -> SemVerWithPre {
        SemVerWithPre {
            core: self.core,
            is_prerelease: self.pre.is_some(),
        }
    }
}

impl Ord for SemVerFull {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| match (self.pre, other.pre) {
                (None, None) => std::cmp::Ordering::Equal,
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(a), Some(b)) => a.cmp(&b),
            })
    }
}

impl PartialOrd for SemVerFull {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVerFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.pre {
            Some(pre) => write!(f, "{}-{pre}", self.core),
            None => fmt::Display::fmt(&self.core, f),
        }
    }
}

/// Parses and compares two version strings using full `SemVer` 2.0.0 pre-release precedence.
#[must_use]
pub fn compare_semver_strings(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    Some(SemVerFull::parse(a)?.cmp(&SemVerFull::parse(b)?))
}

impl Ord for SemVerWithPre {
    #[inline]
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.core
            .cmp(&other.core)
            .then_with(|| (!self.is_prerelease).cmp(&!other.is_prerelease))
    }
}

impl PartialOrd for SemVerWithPre {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for SemVerWithPre {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_prerelease {
            write!(f, "{}-pre", self.core)
        } else {
            fmt::Display::fmt(&self.core, f)
        }
    }
}

#[inline]
fn parse_u32_bytes(b: &[u8], i: &mut usize) -> Option<u32> {
    let start = *i;
    let mut val = 0u32;
    while *i < b.len() {
        let d = b[*i].wrapping_sub(b'0');
        if d > 9 {
            break;
        }
        val = val.checked_mul(10)?.checked_add(u32::from(d))?;
        *i += 1;
    }
    if *i == start { None } else { Some(val) }
}

impl SemVer {
    /// Parses `"v1.2.3"` or `"1.2.3-beta.1"` (strips a single leading `v`/`V` and optional
    /// pre-release/build suffix) with **0 heap allocations**.
    #[inline]
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::parse_with_prerelease(raw).map(|(core, _)| core)
    }

    /// Parses `raw` into `(SemVer, is_prerelease)` with **0 heap allocations**.
    #[inline]
    #[must_use]
    pub fn parse_with_prerelease(raw: &str) -> Option<(Self, bool)> {
        let mut b = raw.as_bytes();
        // Fast ASCII trim (falls back to Unicode trim only if non-ASCII bytes are at edges).
        while let Some(&first) = b.first() {
            if first.is_ascii_whitespace() {
                b = &b[1..];
            } else if first >= 0x80 {
                b = raw.trim().as_bytes();
                break;
            } else {
                break;
            }
        }
        while let Some(&last) = b.last() {
            if last.is_ascii_whitespace() {
                b = &b[..b.len() - 1];
            } else if last >= 0x80 {
                b = raw.trim().as_bytes();
                break;
            } else {
                break;
            }
        }

        let mut i = 0usize;
        if let Some(&first) = b.first()
            && matches!(first, b'v' | b'V')
        {
            i = 1;
        }

        let major = parse_u32_bytes(b, &mut i)?;
        if i >= b.len() || b[i] != b'.' {
            return None;
        }
        i += 1;

        let minor = parse_u32_bytes(b, &mut i)?;
        let patch = if i < b.len() && b[i] == b'.' {
            i += 1;
            parse_u32_bytes(b, &mut i)?
        } else {
            0
        };

        let mut is_prerelease = false;
        if i < b.len() {
            // Only a non-empty `-prerelease` or `+build` suffix is permitted after core version.
            if !matches!(b[i], b'-' | b'+') || i + 1 >= b.len() {
                return None;
            }
            is_prerelease = b[i] == b'-';
        }

        Some((
            Self {
                major,
                minor,
                patch,
            },
            is_prerelease,
        ))
    }
}

impl SemVerWithPre {
    /// Parses a `SemVer` string preserving whether a `-prerelease` suffix is present (`0` heap allocs).
    #[inline]
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        SemVer::parse_with_prerelease(raw).map(|(core, is_prerelease)| Self {
            core,
            is_prerelease,
        })
    }
}

impl fmt::Display for SemVer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// Errors produced by [`check_for_updates`].
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum UpdateError {
    #[error("update checks are disabled (opt-in required)")]
    OptInDisabled,
    #[error("network/offline error: {0}")]
    Transport(String),
    #[error("invalid GitHub release JSON: {0}")]
    InvalidPayload(String),
    #[error("invalid version tag: {0}")]
    InvalidVersion(String),
}

/// Parsed release metadata returned by GitHub's `/releases/latest` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag_name: String,
    pub name: String,
    pub html_url: String,
    pub body: String,
    pub published_at: String,
}

/// Result of comparing the running app version against the latest GitHub release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateStatus {
    UpToDate {
        current: SemVer,
    },
    UpdateAvailable {
        current: SemVer,
        latest: ReleaseInfo,
    },
}

/// Injectable HTTP transport trait (enables 100% deterministic offline unit tests and lets
/// the desktop shell plug in its TLS/HTTP client with strict timeout and no tracking headers).
pub trait ReleaseTransport {
    /// Fetches raw JSON text from `url` within `timeout`.
    ///
    /// # Errors
    /// Returns [`UpdateError::Transport`] on timeout, DNS/offline failure, or non-2xx HTTP status.
    fn fetch_latest_json(&self, url: &str, timeout: Duration) -> Result<String, UpdateError>;
}

/// Offline-safe transport stub that always returns [`UpdateError::Transport`] without touching
/// the network (safe default when no network backend is wired).
#[derive(Debug, Default, Clone, Copy)]
pub struct OfflineTransport;

impl ReleaseTransport for OfflineTransport {
    fn fetch_latest_json(&self, _url: &str, _timeout: Duration) -> Result<String, UpdateError> {
        Err(UpdateError::Transport("offline mode".to_owned()))
    }
}

#[derive(Deserialize)]
struct GitHubReleaseDto {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

#[derive(Clone, Copy)]
struct FastReleaseSpans {
    tag_name: (usize, usize),
    name: Option<(usize, usize)>,
    html_url: Option<(usize, usize)>,
    body: Option<(usize, usize)>,
    published_at: Option<(usize, usize)>,
    draft: bool,
    prerelease: bool,
}

#[inline(always)]
#[allow(clippy::inline_always)]
fn skip_json_ws(b: &[u8], i: &mut usize) {
    if let Some(&ch) = b.get(*i)
        && ch <= b' '
        && matches!(ch, b' ' | b'\t' | b'\r' | b'\n')
    {
        *i += 1;
        while let Some(&c) = b.get(*i) {
            if matches!(c, b' ' | b'\t' | b'\r' | b'\n') {
                *i += 1;
            } else {
                break;
            }
        }
    }
}

#[inline]
fn scan_plain_span(b: &[u8], i: &mut usize) -> Option<(usize, usize)> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    const SP: u64 = 0x2020_2020_2020_2020;
    const QT: u64 = 0x2222_2222_2222_2222;
    const BS: u64 = 0x5C5C_5C5C_5C5C_5C5C;

    if *b.get(*i)? != b'"' {
        return None;
    }
    let start = *i + 1;
    let rest = b.get(start..)?;
    let mut pos = 0usize;
    let (chunks, rem) = rest.as_chunks::<8>();
    for chunk in chunks {
        let w = u64::from_le_bytes(*chunk);
        let ctrl = w.wrapping_sub(SP) & !w & HI;
        let q = (w ^ QT).wrapping_sub(LO) & !(w ^ QT) & HI;
        let bs = (w ^ BS).wrapping_sub(LO) & !(w ^ BS) & HI;
        let hit = ctrl | q | bs;
        if hit != 0 {
            let rel = pos + ((hit.trailing_zeros() as usize) >> 3);
            if *rest.get(rel)? != b'"' {
                return None;
            }
            let end = start + rel;
            *i = end + 1;
            return Some((start, end));
        }
        pos += 8;
    }
    for &ch in rem {
        if ch == b'"' {
            let end = start + pos;
            *i = end + 1;
            return Some((start, end));
        }
        if ch < 0x20 || ch == b'\\' {
            return None;
        }
        pos += 1;
    }
    None
}

#[derive(Clone, Copy)]
enum OptSpan {
    Null,
    Span(usize, usize),
}

impl OptSpan {
    #[inline]
    const fn into_option(self) -> Option<(usize, usize)> {
        match self {
            Self::Null => None,
            Self::Span(s, e) => Some((s, e)),
        }
    }
}

#[inline]
fn parse_opt_plain_span(b: &[u8], i: &mut usize) -> Option<OptSpan> {
    match b.get(*i).copied()? {
        b'"' => scan_plain_span(b, i).map(|(s, e)| OptSpan::Span(s, e)),
        b'n' if b.get(*i..*i + 4) == Some(b"null") => {
            *i += 4;
            Some(OptSpan::Null)
        }
        _ => None,
    }
}

#[inline]
fn parse_json_bool(b: &[u8], i: &mut usize) -> Option<bool> {
    if b.get(*i..*i + 4) == Some(b"true") {
        *i += 4;
        Some(true)
    } else if b.get(*i..*i + 5) == Some(b"false") {
        *i += 5;
        Some(false)
    } else {
        None
    }
}

#[inline]
fn skip_flat_unknown_value(b: &[u8], i: &mut usize) -> Option<()> {
    match b.get(*i).copied()? {
        b'"' => {
            scan_plain_span(b, i)?;
            Some(())
        }
        b'n' if b.get(*i..*i + 4) == Some(b"null") => {
            *i += 4;
            Some(())
        }
        b't' if b.get(*i..*i + 4) == Some(b"true") => {
            *i += 4;
            Some(())
        }
        b'f' if b.get(*i..*i + 5) == Some(b"false") => {
            *i += 5;
            Some(())
        }
        // Defer numbers, nested `{...}` / `[...]`, escapes, and malformed syntax to `serde_json`.
        _ => None,
    }
}

#[inline]
fn mark_seen_once(seen_mask: &mut u8, bit: u8) -> Option<()> {
    if (*seen_mask & bit) != 0 {
        return None;
    }
    *seen_mask |= bit;
    Some(())
}

/// Fast-path parser for flat, unescaped GitHub release JSON objects returning byte spans inside
/// `raw` with zero heap allocations. Returns `None` on any escaped string, nested object/array,
/// unknown number, duplicate key, or malformed input so `serde_json` handles it with identical
/// semantics and error reporting.
#[inline]
fn try_parse_release_dto_fast(raw: &str) -> Option<FastReleaseSpans> {
    const SEEN_TAG: u8 = 1 << 0;
    const SEEN_NAME: u8 = 1 << 1;
    const SEEN_HTML_URL: u8 = 1 << 2;
    const SEEN_BODY: u8 = 1 << 3;
    const SEEN_PUBLISHED_AT: u8 = 1 << 4;
    const SEEN_DRAFT: u8 = 1 << 5;
    const SEEN_PRERELEASE: u8 = 1 << 6;

    let b = raw.as_bytes();
    let mut i = 0usize;
    skip_json_ws(b, &mut i);
    if b.get(i).copied() != Some(b'{') {
        return None;
    }
    i += 1;
    skip_json_ws(b, &mut i);
    if b.get(i).copied() == Some(b'}') {
        return None;
    }

    let mut seen = 0u8;
    let mut tag_name: Option<(usize, usize)> = None;
    let mut name: Option<(usize, usize)> = None;
    let mut html_url: Option<(usize, usize)> = None;
    let mut body: Option<(usize, usize)> = None;
    let mut published_at: Option<(usize, usize)> = None;
    let mut draft = false;
    let mut prerelease = false;

    loop {
        let (ks, ke) = scan_plain_span(b, &mut i)?;
        let key = b.get(ks..ke)?;
        skip_json_ws(b, &mut i);
        if b.get(i).copied() != Some(b':') {
            return None;
        }
        i += 1;
        skip_json_ws(b, &mut i);

        match key {
            b"tag_name" => {
                mark_seen_once(&mut seen, SEEN_TAG)?;
                tag_name = Some(scan_plain_span(b, &mut i)?);
            }
            b"name" => {
                mark_seen_once(&mut seen, SEEN_NAME)?;
                name = parse_opt_plain_span(b, &mut i)?.into_option();
            }
            b"html_url" => {
                mark_seen_once(&mut seen, SEEN_HTML_URL)?;
                html_url = parse_opt_plain_span(b, &mut i)?.into_option();
            }
            b"body" => {
                mark_seen_once(&mut seen, SEEN_BODY)?;
                body = parse_opt_plain_span(b, &mut i)?.into_option();
            }
            b"published_at" => {
                mark_seen_once(&mut seen, SEEN_PUBLISHED_AT)?;
                published_at = parse_opt_plain_span(b, &mut i)?.into_option();
            }
            b"draft" => {
                mark_seen_once(&mut seen, SEEN_DRAFT)?;
                draft = parse_json_bool(b, &mut i)?;
            }
            b"prerelease" => {
                mark_seen_once(&mut seen, SEEN_PRERELEASE)?;
                prerelease = parse_json_bool(b, &mut i)?;
            }
            _ => skip_flat_unknown_value(b, &mut i)?,
        }

        skip_json_ws(b, &mut i);
        match b.get(i).copied() {
            Some(b',') => {
                i += 1;
                skip_json_ws(b, &mut i);
            }
            Some(b'}') => {
                i += 1;
                break;
            }
            _ => return None,
        }
    }

    skip_json_ws(b, &mut i);
    if i != b.len() {
        return None;
    }

    Some(FastReleaseSpans {
        tag_name: tag_name?,
        name,
        html_url,
        body,
        published_at,
        draft,
        prerelease,
    })
}

#[inline]
fn take_span_reusing(mut raw: String, span: (usize, usize)) -> String {
    let (start, end) = span;
    if start <= end && end <= raw.len() && raw.is_char_boundary(start) && raw.is_char_boundary(end)
    {
        raw.truncate(end);
        if start > 0 {
            raw.drain(..start);
        }
        raw
    } else {
        String::new()
    }
}

#[cold]
#[inline(never)]
fn check_for_updates_slow(current: SemVerWithPre, raw: &str) -> Result<UpdateStatus, UpdateError> {
    let dto: GitHubReleaseDto =
        serde_json::from_str(raw).map_err(|e| UpdateError::InvalidPayload(e.to_string()))?;
    let latest_ver = SemVerWithPre::parse(&dto.tag_name)
        .ok_or_else(|| UpdateError::InvalidVersion(dto.tag_name.clone()))?;
    if dto.draft || dto.prerelease || latest_ver.is_prerelease {
        return Ok(UpdateStatus::UpToDate {
            current: current.core,
        });
    }

    if latest_ver > current {
        let name = dto.name.unwrap_or_default();
        let html_url = dto
            .html_url
            .filter(|url| is_valid_release_html_url(url))
            .unwrap_or_default();
        Ok(UpdateStatus::UpdateAvailable {
            current: current.core,
            latest: ReleaseInfo {
                version: latest_ver.core,
                tag_name: dto.tag_name,
                name,
                html_url,
                body: dto.body.unwrap_or_default(),
                published_at: dto.published_at.unwrap_or_default(),
            },
        })
    } else {
        Ok(UpdateStatus::UpToDate {
            current: current.core,
        })
    }
}

/// Checks for updates against [`RELEASES_API_URL`] only when `opt_in_enabled` is `true`.
///
/// # Errors
/// Returns [`UpdateError::OptInDisabled`] when `opt_in_enabled == false`, or transport/parse errors.
pub fn check_for_updates(
    current: SemVer,
    opt_in_enabled: bool,
    timeout: Duration,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateStatus, UpdateError> {
    check_for_updates_semver(
        SemVerWithPre {
            core: current,
            is_prerelease: false,
        },
        opt_in_enabled,
        timeout,
        transport,
    )
}

/// Checks for updates using full `SemVer` 2.0.0 pre-release precedence via [`SemVerFull`].
///
/// # Errors
/// Returns [`UpdateError::OptInDisabled`] when `opt_in_enabled == false`, or transport/parse errors.
pub fn check_for_updates_full(
    current: SemVerFull,
    opt_in_enabled: bool,
    allow_prerelease_targets: bool,
    timeout: Duration,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateStatus, UpdateError> {
    if !opt_in_enabled {
        return Err(UpdateError::OptInDisabled);
    }
    let raw = transport.fetch_latest_json(RELEASES_API_URL, timeout)?;
    let dto: GitHubReleaseDto =
        serde_json::from_str(&raw).map_err(|e| UpdateError::InvalidPayload(e.to_string()))?;
    let latest_ver = SemVerFull::parse(&dto.tag_name)
        .ok_or_else(|| UpdateError::InvalidVersion(dto.tag_name.clone()))?;
    let is_pre = dto.prerelease || latest_ver.pre.is_some();
    if dto.draft || (!allow_prerelease_targets && is_pre) || latest_ver <= current {
        return Ok(UpdateStatus::UpToDate {
            current: current.core,
        });
    }
    Ok(UpdateStatus::UpdateAvailable {
        current: current.core,
        latest: ReleaseInfo {
            version: latest_ver.core,
            tag_name: dto.tag_name,
            name: dto.name.unwrap_or_default(),
            html_url: dto
                .html_url
                .filter(|url| is_valid_release_html_url(url))
                .unwrap_or_default(),
            body: dto.body.unwrap_or_default(),
            published_at: dto.published_at.unwrap_or_default(),
        },
    })
}

/// Checks for updates using full [`SemVerWithPre`] comparison so pre-release builds (such as
/// `"1.0.0-rc.1"`) are notified when matching stable `"1.0.0"` is released.
///
/// # Errors
/// Returns [`UpdateError::OptInDisabled`] when `opt_in_enabled == false`, or transport/parse errors.
pub fn check_for_updates_semver(
    current: SemVerWithPre,
    opt_in_enabled: bool,
    timeout: Duration,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateStatus, UpdateError> {
    if !opt_in_enabled {
        return Err(UpdateError::OptInDisabled);
    }
    let raw = transport.fetch_latest_json(RELEASES_API_URL, timeout)?;
    let Some(spans) = try_parse_release_dto_fast(&raw) else {
        return check_for_updates_slow(current, &raw);
    };
    let tag_slice = raw.get(spans.tag_name.0..spans.tag_name.1).unwrap_or("");
    let Some(latest_ver) = SemVerWithPre::parse(tag_slice) else {
        return Err(UpdateError::InvalidVersion(take_span_reusing(
            raw,
            spans.tag_name,
        )));
    };
    if spans.draft || spans.prerelease || latest_ver.is_prerelease || latest_ver <= current {
        return Ok(UpdateStatus::UpToDate {
            current: current.core,
        });
    }
    let tag_name = raw
        .get(spans.tag_name.0..spans.tag_name.1)
        .unwrap_or("")
        .to_owned();
    let name = spans
        .name
        .and_then(|(s, e)| raw.get(s..e))
        .map_or_else(String::new, str::to_owned);
    let html_url = spans
        .html_url
        .and_then(|(s, e)| raw.get(s..e))
        .filter(|url| is_valid_release_html_url(url))
        .map_or_else(String::new, str::to_owned);
    let published_at = spans
        .published_at
        .and_then(|(s, e)| raw.get(s..e))
        .map_or_else(String::new, str::to_owned);
    let body = match spans.body {
        Some(span) => take_span_reusing(raw, span),
        None => String::new(),
    };
    Ok(UpdateStatus::UpdateAvailable {
        current: current.core,
        latest: ReleaseInfo {
            version: latest_ver.core,
            tag_name,
            name,
            html_url,
            body,
            published_at,
        },
    })
}

/// Checks for updates by querying [`RELEASES_LIST_API_URL`] and scanning all non-draft,
/// non-prerelease releases with valid `SemVer` tags, cleanly ignoring non-app/helper tags such as
/// `native-deps-v2`. Also accepts a single release object payload for mock compatibility.
///
/// # Errors
/// Returns [`UpdateError::OptInDisabled`] when `opt_in_enabled == false`, or transport/JSON errors.
pub fn check_for_updates_from_releases(
    current: SemVerWithPre,
    opt_in_enabled: bool,
    timeout: Duration,
    transport: &dyn ReleaseTransport,
) -> Result<UpdateStatus, UpdateError> {
    if !opt_in_enabled {
        return Err(UpdateError::OptInDisabled);
    }
    let raw = transport.fetch_latest_json(RELEASES_LIST_API_URL, timeout)?;
    let dtos: Vec<GitHubReleaseDto> = if raw.trim_start().starts_with('[') {
        serde_json::from_str(&raw).map_err(|e| UpdateError::InvalidPayload(e.to_string()))?
    } else {
        let single: GitHubReleaseDto =
            serde_json::from_str(&raw).map_err(|e| UpdateError::InvalidPayload(e.to_string()))?;
        vec![single]
    };

    let mut best: Option<(SemVerWithPre, GitHubReleaseDto)> = None;
    for dto in dtos {
        if dto.draft || dto.prerelease {
            continue;
        }
        let Some(ver) = SemVerWithPre::parse(&dto.tag_name) else {
            // Non-app / helper release tags such as `native-deps-v2` are skipped cleanly.
            continue;
        };
        if ver.is_prerelease || ver <= current {
            continue;
        }
        let is_newer = best.as_ref().is_none_or(|(cur_best, _)| ver > *cur_best);
        if is_newer {
            best = Some((ver, dto));
        }
    }

    if let Some((latest_ver, dto)) = best {
        let name = dto.name.unwrap_or_default();
        let html_url = dto
            .html_url
            .filter(|url| is_valid_release_html_url(url))
            .unwrap_or_default();
        Ok(UpdateStatus::UpdateAvailable {
            current: current.core,
            latest: ReleaseInfo {
                version: latest_ver.core,
                tag_name: dto.tag_name,
                name,
                html_url,
                body: dto.body.unwrap_or_default(),
                published_at: dto.published_at.unwrap_or_default(),
            },
        })
    } else {
        Ok(UpdateStatus::UpToDate {
            current: current.core,
        })
    }
}

/// Non-blocking variant of [`show_update_dialog`]: renders the dialog without performing HTTP I/O
/// on the UI thread, returning `true` when the user clicked "Check Now".
pub fn show_update_dialog_nonblocking(
    ui: &mut Ui,
    state: &mut UpdateDialogState,
    current: SemVer,
    catalog: &Catalog,
) -> bool {
    show_update_dialog_inner(ui, state, current, catalog)
}

/// UI state for the egui update / release-notes dialog.
#[derive(Debug, Clone, Default)]
pub struct UpdateDialogState {
    pub opt_in: bool,
    pub status: Option<Result<UpdateStatus, String>>,
}

/// Renders the egui Check for Updates & Release Notes viewer.
pub fn show_update_dialog(
    ui: &mut Ui,
    state: &mut UpdateDialogState,
    current: SemVer,
    transport: &dyn ReleaseTransport,
    catalog: &Catalog,
) {
    if show_update_dialog_inner(ui, state, current, catalog) {
        state.status = Some(
            check_for_updates(current, state.opt_in, DEFAULT_TIMEOUT, transport)
                .map_err(|e| e.to_string()),
        );
    }
}

fn show_update_dialog_inner(
    ui: &mut Ui,
    state: &mut UpdateDialogState,
    current: SemVer,
    catalog: &Catalog,
) -> bool {
    let mut check_clicked = false;
    ui.heading(catalog.get("update-title").unwrap_or("Check for Updates"));
    ui.checkbox(
        &mut state.opt_in,
        catalog
            .get("update-opt-in")
            .unwrap_or("Enable optional update checks (GitHub Releases)"),
    );
    let mut buf = String::with_capacity(96);
    let cur_str = current.to_string();
    ui.horizontal(|ui| {
        if ui
            .add_enabled(
                state.opt_in,
                egui::Button::new(catalog.get("update-check-now").unwrap_or("Check Now")),
            )
            .clicked()
        {
            check_clicked = true;
        }
        if catalog.format_into("update-current-version", &[("version", &cur_str)], &mut buf) {
            ui.label(&buf);
        } else {
            ui.label(format!("Current version: {cur_str}"));
        }
    });

    ui.separator();
    match &state.status {
        None => {
            ui.label(
                catalog
                    .get("update-not-checked")
                    .unwrap_or("No update check performed yet."),
            );
        }
        Some(Err(err)) => {
            if catalog.format_into("update-error", &[("error", err)], &mut buf) {
                ui.label(&buf);
            } else {
                ui.label(format!("Unable to check updates: {err}"));
            }
        }
        Some(Ok(UpdateStatus::UpToDate { .. })) => {
            ui.label(
                catalog
                    .get("update-up-to-date")
                    .unwrap_or("You are running the latest version."),
            );
        }
        Some(Ok(UpdateStatus::UpdateAvailable { latest, .. })) => {
            let ver_label = if latest.name.is_empty() || latest.name == latest.tag_name {
                latest.tag_name.clone()
            } else {
                format!("{} ({})", latest.name, latest.tag_name)
            };
            if catalog.format_into("update-available", &[("version", &ver_label)], &mut buf) {
                ui.strong(&buf);
            } else {
                ui.strong(format!("New version available: {ver_label}"));
            }
            if is_valid_release_html_url(&latest.html_url) {
                ui.hyperlink_to(
                    catalog
                        .get("update-open-release")
                        .unwrap_or("Open GitHub Release"),
                    &latest.html_url,
                );
            }
            ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
                ui.label(&latest.body);
            });
        }
    }
    check_clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui_kittest::Harness;
    use i18n_catalog::Locale;

    struct MockTransport {
        response: Result<String, UpdateError>,
    }
    impl ReleaseTransport for MockTransport {
        fn fetch_latest_json(&self, url: &str, _timeout: Duration) -> Result<String, UpdateError> {
            assert_eq!(url, RELEASES_API_URL);
            self.response.clone()
        }
    }

    #[test]
    fn opt_in_gating_update_detection_offline_and_viewer() {
        let mock = MockTransport {
            response: Ok(r###"{
                "tag_name": "v0.3.0",
                "name": "HLouis Sub Edit 0.3.0",
                "html_url": "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v0.3.0",
                "body": "## What's New\n- Karaoke Templater (LuaJIT)\n- 64+ track MKV importer",
                "published_at": "2026-11-27T12:00:00Z"
            }"###
                .to_owned()),
        };

        let cur = SemVer::parse("0.2.0").expect("semver");
        // Opt-in disabled -> blocked
        assert_eq!(
            check_for_updates(cur, false, DEFAULT_TIMEOUT, &mock),
            Err(UpdateError::OptInDisabled)
        );
        // Opt-in enabled -> update available
        let status = check_for_updates(cur, true, DEFAULT_TIMEOUT, &mock).expect("ok");
        assert!(matches!(status, UpdateStatus::UpdateAvailable { .. }));
        // Same or newer version -> up to date
        let newer = SemVer::parse("v0.3.0").expect("semver");
        assert_eq!(
            check_for_updates(newer, true, DEFAULT_TIMEOUT, &mock).expect("ok"),
            UpdateStatus::UpToDate { current: newer }
        );
        // Offline safe
        assert!(check_for_updates(cur, true, DEFAULT_TIMEOUT, &OfflineTransport).is_err());

        // Render egui release-notes viewer in EN locale.
        let mut state = UpdateDialogState {
            opt_in: true,
            status: Some(Ok(status)),
        };
        let cat = Catalog::for_locale(Locale::En);
        let builder = Harness::builder().with_accessibility_check(false);
        let mut harness = builder.build_ui(|ui| {
            show_update_dialog(ui, &mut state, cur, &mock, &cat);
        });
        harness.run();

        // Verify VI catalog covers all update dialog keys.
        let vi = Catalog::for_locale(Locale::Vi);
        let mut buf = String::new();
        assert!(vi.format_into("update-current-version", &[("version", "0.2.0")], &mut buf));
        assert!(buf.contains("0.2.0"));
        assert!(vi.format_into("update-available", &[("version", "v0.3.0")], &mut buf));
        assert!(buf.contains("v0.3.0"));
        assert!(vi.get("update-open-release").is_some());
    }

    #[test]
    fn semver_parse_rejects_malformed_and_github_null_fields_and_draft() {
        // Regression: single 'v'/'V' prefix only, no extra dot parts, no '+' sign, no empty suffix.
        assert_eq!(
            SemVer::parse("v1.23.45-rc.1"),
            Some(SemVer {
                major: 1,
                minor: 23,
                patch: 45
            })
        );
        assert_eq!(
            SemVer::parse("V2.5"),
            Some(SemVer {
                major: 2,
                minor: 5,
                patch: 0
            })
        );
        assert_eq!(SemVer::parse("vv1.2.3"), None);
        assert_eq!(SemVer::parse("1.2.3.4"), None);
        assert_eq!(SemVer::parse("1.+2.3"), None);
        assert_eq!(SemVer::parse("1.2.3-"), None);
        assert_eq!(SemVer::parse("1.2.3+"), None);
        assert_eq!(SemVer::parse("1.2.3abc"), None);

        // Regression: GitHub API returns null for name/body when unset.
        let null_fields = MockTransport {
            response: Ok(
                r#"{"tag_name":"v0.4.0","name":null,"body":null,"html_url":null}"#.to_owned(),
            ),
        };
        let cur = SemVer::parse("0.2.0").expect("cur");
        let st = check_for_updates(cur, true, DEFAULT_TIMEOUT, &null_fields).expect("ok");
        assert!(matches!(st, UpdateStatus::UpdateAvailable { .. }));

        // Regression: draft and prerelease entries must not be offered as stable updates.
        let draft_rel = MockTransport {
            response: Ok(r#"{"tag_name":"v9.9.9","draft":true}"#.to_owned()),
        };
        assert_eq!(
            check_for_updates(cur, true, DEFAULT_TIMEOUT, &draft_rel).expect("ok"),
            UpdateStatus::UpToDate { current: cur }
        );
        let pre_rel = MockTransport {
            response: Ok(r#"{"tag_name":"v9.9.9-rc.1","prerelease":true}"#.to_owned()),
        };
        assert_eq!(
            check_for_updates(cur, true, DEFAULT_TIMEOUT, &pre_rel).expect("ok"),
            UpdateStatus::UpToDate { current: cur }
        );
    }

    #[test]
    fn g19_prerelease_semver_ordering_and_nonblocking_dialog() {
        let pre = SemVerWithPre::parse("1.0.0-rc.1").expect("pre");
        let stable = SemVerWithPre::parse("1.0.0").expect("stable");
        assert!(stable > pre);

        let stable_rel = MockTransport {
            response: Ok(r#"{"tag_name":"v1.0.0","prerelease":false,"draft":false}"#.to_owned()),
        };
        let status = check_for_updates_semver(pre, true, DEFAULT_TIMEOUT, &stable_rel).expect("ok");
        assert!(matches!(status, UpdateStatus::UpdateAvailable { .. }));

        // Non-blocking dialog never calls network transport synchronously inside Ui.
        let mut state = UpdateDialogState {
            opt_in: true,
            status: None,
        };
        let cat = Catalog::for_locale(Locale::En);
        let cur = SemVer::parse("1.0.0").expect("cur");
        let mut clicked = false;
        let builder = Harness::builder().with_accessibility_check(false);
        let mut harness = builder.build_ui(|ui| {
            clicked = show_update_dialog_nonblocking(ui, &mut state, cur, &cat);
        });
        harness.run();
        drop(harness);
        assert!(!clicked);
    }

    #[test]
    fn w14_p2_rejects_non_https_and_external_release_html_urls() {
        let cur = SemVer::parse("0.2.0").expect("cur");
        for bad_url in [
            "http://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0",
            "https://evil.example.com/phish",
            "https://github.com/other/repo/releases/tag/v1.0.0",
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0 bad",
        ] {
            let escaped = bad_url.replace('\\', "\\\\");
            let mock = MockTransport {
                response: Ok(format!(r#"{{"tag_name":"v1.0.0","html_url":"{escaped}"}}"#)),
            };
            let status = check_for_updates(cur, true, DEFAULT_TIMEOUT, &mock).expect("ok");
            match status {
                UpdateStatus::UpdateAvailable { latest, .. } => {
                    assert!(
                        latest.html_url.is_empty(),
                        "unsafe html_url '{bad_url}' must be stripped, got '{}'",
                        latest.html_url
                    );
                }
                UpdateStatus::UpToDate { .. } => panic!("expected UpdateAvailable"),
            }
            assert!(!is_valid_release_html_url(bad_url));
        }
        assert!(!is_valid_release_html_url(
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0\x7f"
        ));
        assert!(is_valid_release_html_url(
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0-αβγ"
        ));

        let good_url = "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0";
        assert!(is_valid_release_html_url(good_url));
        let mock_good = MockTransport {
            response: Ok(format!(
                r#"{{"tag_name":"v1.0.0","html_url":"{good_url}"}}"#
            )),
        };
        let status = check_for_updates(cur, true, DEFAULT_TIMEOUT, &mock_good).expect("ok");
        match status {
            UpdateStatus::UpdateAvailable { latest, .. } => {
                assert_eq!(latest.html_url, good_url);
            }
            UpdateStatus::UpToDate { .. } => panic!("expected UpdateAvailable"),
        }
    }

    #[test]
    fn w14_p2_fast_release_json_parser_matches_serde_across_fast_and_fallback_payloads() {
        let cur = SemVer::parse("0.2.0").expect("cur");

        // Flat unescaped JSON exercises the zero-escape fast path (`try_parse_release_dto_fast`),
        // including unknown string/bool/null fields and surrounding whitespace.
        let fast_json = concat!(
            "  { \"unknown_s\" : \"skip\" , \"unknown_b\" : true , \"unknown_n\" : null , ",
            "\"tag_name\": \"v0.3.0\", \"name\": \"0.3.0\", ",
            "\"html_url\": \"https://github.com/suppercop/hlouis-sub-edit/releases/tag/v0.3.0\", ",
            "\"body\": \"notes\", \"published_at\": \"2026-11-27T12:00:00Z\" } \n"
        );
        assert!(try_parse_release_dto_fast(fast_json).is_some());
        let fast_status = check_for_updates(
            cur,
            true,
            DEFAULT_TIMEOUT,
            &MockTransport {
                response: Ok(fast_json.to_owned()),
            },
        )
        .expect("fast parse ok");
        assert!(matches!(fast_status, UpdateStatus::UpdateAvailable { .. }));

        // Escaped strings (`\n`, `\"`) and nested objects/arrays (`"author"`, `"assets"`) must
        // cleanly fall back to `serde_json` and still parse identically.
        let nested_json = r#"{"author":{"login":"suppercop"},"assets":[1,2],"tag_name":"v0.3.0","name":"v0.3 \"Final\"","html_url":"https://github.com/suppercop/hlouis-sub-edit/releases/tag/v0.3.0","body":"Line 1\nLine 2","published_at":null}"#;
        assert!(try_parse_release_dto_fast(nested_json).is_none());
        let nested_status = check_for_updates(
            cur,
            true,
            DEFAULT_TIMEOUT,
            &MockTransport {
                response: Ok(nested_json.to_owned()),
            },
        )
        .expect("fallback parse ok");
        match nested_status {
            UpdateStatus::UpdateAvailable { latest, .. } => {
                assert_eq!(latest.name, "v0.3 \"Final\"");
                assert_eq!(latest.body, "Line 1\nLine 2");
                assert_eq!(latest.published_at, "");
            }
            UpdateStatus::UpToDate { .. } => panic!("expected UpdateAvailable"),
        }

        // Malformed JSON (trailing comma, trailing tokens, missing tag_name) must fall back to
        // `serde_json` and return `UpdateError::InvalidPayload`.
        for bad_json in [
            r#"{"tag_name":"v0.3.0",}"#,
            r#"{"tag_name":"v0.3.0"} trailing"#,
            r#"{"name":"missing tag"}"#,
            "{\"tag_name\":\"raw\nnewline\"}",
        ] {
            assert!(try_parse_release_dto_fast(bad_json).is_none());
            let err = check_for_updates(
                cur,
                true,
                DEFAULT_TIMEOUT,
                &MockTransport {
                    response: Ok(bad_json.to_owned()),
                },
            )
            .expect_err("bad JSON must error");
            assert!(matches!(err, UpdateError::InvalidPayload(_)));
        }
    }

    #[test]
    fn w14_rejects_release_url_traversal_and_reuses_raw_buffer_for_body() {
        let cur = SemVer::parse("0.2.0").expect("cur");
        for bad_url in [
            "https://github.com/suppercop/hlouis-sub-edit/../../evil/repo",
            "https://github.com/suppercop/hlouis-sub-edit/releases/../evil",
            "https://github.com/suppercop/hlouis-sub-edit/issues/96",
            "https://github.com/suppercop/hlouis-sub-edit/releases/",
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0?redirect=evil",
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0#frag",
            "https://github.com/suppercop/hlouis-sub-edit/releases/tag/user@evil.com",
            r"https://github.com/suppercop/hlouis-sub-edit/releases/tag\..\..\evil",
        ] {
            assert!(
                !is_valid_release_html_url(bad_url),
                "expected traversal/non-release url rejected: {bad_url}"
            );
            let escaped = bad_url.replace('\\', "\\\\");
            let mock = MockTransport {
                response: Ok(format!(r#"{{"tag_name":"v1.0.0","html_url":"{escaped}"}}"#)),
            };
            let st = check_for_updates(cur, true, DEFAULT_TIMEOUT, &mock).expect("ok");
            match st {
                UpdateStatus::UpdateAvailable { latest, .. } => {
                    assert!(
                        latest.html_url.is_empty(),
                        "url must be stripped: {bad_url}"
                    );
                }
                UpdateStatus::UpToDate { .. } => panic!("expected UpdateAvailable"),
            }
        }

        // Verify `raw` buffer (64 KiB) is reused for `body` instead of pinning capacity in `tag_name`.
        let big_body = "x".repeat(64 * 1024);
        let payload = format!(
            r#"{{"tag_name":"v1.0.0","html_url":"https://github.com/suppercop/hlouis-sub-edit/releases/tag/v1.0.0","body":"{big_body}"}}"#
        );
        let st = check_for_updates(
            cur,
            true,
            DEFAULT_TIMEOUT,
            &MockTransport {
                response: Ok(payload),
            },
        )
        .expect("ok");
        match st {
            UpdateStatus::UpdateAvailable { latest, .. } => {
                assert_eq!(latest.tag_name, "v1.0.0");
                assert!(
                    latest.tag_name.capacity() < 256,
                    "tag_name must not retain large JSON buffer capacity (got {})",
                    latest.tag_name.capacity()
                );
                assert_eq!(latest.body.len(), 64 * 1024);
            }
            UpdateStatus::UpToDate { .. } => panic!("expected UpdateAvailable"),
        }
    }

    #[test]
    fn semver_2_0_0_prerelease_ordering_and_update_check_full() {
        let seq = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        let parsed: Vec<SemVerFull> = seq
            .iter()
            .map(|s| SemVerFull::parse(s).expect("valid semver"))
            .collect();
        for win in parsed.windows(2) {
            assert!(win[0] < win[1], "{} must sort before {}", win[0], win[1]);
        }
        assert_eq!(
            compare_semver_strings("v1.0.0-rc.1+build.5", "1.0.0-rc.1+build.99"),
            Some(std::cmp::Ordering::Equal)
        );
        assert!(SemVerFull::parse("1.0.0-01").is_none());

        let cur = SemVerFull::parse("1.0.0-alpha.1").expect("cur");
        let beta_rel = MockTransport {
            response: Ok(
                r#"{"tag_name":"v1.0.0-beta.1","prerelease":true,"draft":false}"#.to_owned(),
            ),
        };
        assert!(matches!(
            check_for_updates_full(cur, true, true, DEFAULT_TIMEOUT, &beta_rel).expect("ok"),
            UpdateStatus::UpdateAvailable { .. }
        ));
        let alpha0_rel = MockTransport {
            response: Ok(
                r#"{"tag_name":"v1.0.0-alpha.0","prerelease":true,"draft":false}"#.to_owned(),
            ),
        };
        assert!(matches!(
            check_for_updates_full(cur, true, true, DEFAULT_TIMEOUT, &alpha0_rel).expect("ok"),
            UpdateStatus::UpToDate { .. }
        ));
    }

    #[test]
    fn releases_list_checker_skips_non_semver_helper_tags_such_as_native_deps() {
        struct ListMock(&'static str);
        impl ReleaseTransport for ListMock {
            fn fetch_latest_json(
                &self,
                url: &str,
                _timeout: Duration,
            ) -> Result<String, UpdateError> {
                assert_eq!(url, RELEASES_LIST_API_URL);
                Ok(self.0.to_owned())
            }
        }

        let payload = r#"[
            {"tag_name":"native-deps-v2","name":"Native Deps","draft":false,"prerelease":false},
            {"tag_name":"draft-tag","name":"Draft","draft":true,"prerelease":false},
            {"tag_name":"v0.2.0","name":"Beta 18","html_url":"https://github.com/suppercop/hlouis-sub-edit/releases/tag/v0.2.0","body":"Release notes","published_at":"2026-12-10T00:00:00Z","draft":false,"prerelease":false}
        ]"#;
        let cur_same = SemVerWithPre::stable(SemVer {
            major: 0,
            minor: 2,
            patch: 0,
        });
        assert_eq!(
            check_for_updates_from_releases(cur_same, true, DEFAULT_TIMEOUT, &ListMock(payload))
                .expect("native-deps-v2 skipped cleanly"),
            UpdateStatus::UpToDate {
                current: cur_same.core
            }
        );

        let cur_older = SemVerWithPre::stable(SemVer {
            major: 0,
            minor: 1,
            patch: 0,
        });
        match check_for_updates_from_releases(cur_older, true, DEFAULT_TIMEOUT, &ListMock(payload))
            .expect("finds newer valid semver after helper release")
        {
            UpdateStatus::UpdateAvailable { latest, .. } => {
                assert_eq!(latest.tag_name, "v0.2.0");
            }
            other @ UpdateStatus::UpToDate { .. } => {
                panic!("expected UpdateAvailable(v0.2.0), got {other:?}");
            }
        }

        // Even if ONLY non-semver tags exist, returns UpToDate cleanly instead of an error.
        let only_helper = r#"[{"tag_name":"native-deps-v2","draft":false,"prerelease":false}]"#;
        assert_eq!(
            check_for_updates_from_releases(
                cur_older,
                true,
                DEFAULT_TIMEOUT,
                &ListMock(only_helper),
            )
            .expect("helper-only feed must not error"),
            UpdateStatus::UpToDate {
                current: cur_older.core
            }
        );
    }
}
