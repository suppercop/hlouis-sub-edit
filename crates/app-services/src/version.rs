//! Offline GitHub Releases JSON parser, semver comparator, release-channel filter, and
//! remind-later / skip-version / rate-limit update-check state machine (no networking).

use serde_json::Value;
use std::cmp::Ordering;
use thiserror::Error;

/// Errors returned by version checking.
#[derive(Debug, Error)]
pub enum VersionError {
    /// Invalid GitHub releases JSON.
    #[error("releases JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    /// Invalid semver string.
    #[error("invalid semver string: {0}")]
    InvalidSemVer(String),
    /// The JSON was valid but is not a release object or an array of them.
    #[error("releases JSON has an unexpected shape (expected an array or object)")]
    UnexpectedShape,
}

/// Update release channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReleaseChannel {
    Stable,
    PreRelease,
}

/// Parsed semantic version (`major.minor.patch[-pre]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

#[inline]
fn parse_u64_prefix(bytes: &[u8], pos: &mut usize) -> Option<u64> {
    let start = *pos;
    let mut val = 0u64;
    while *pos < bytes.len() {
        let d = bytes[*pos].wrapping_sub(b'0');
        if d > 9 {
            break;
        }
        val = val.checked_mul(10)?.checked_add(u64::from(d))?;
        *pos += 1;
    }
    (*pos > start).then_some(val)
}

#[inline]
fn is_valid_dot_identifiers_bytes(bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    let mut id_len = 0usize;
    for &b in bytes {
        if b == b'.' {
            if id_len == 0 {
                return false;
            }
            id_len = 0;
        } else if b.is_ascii_alphanumeric() || b == b'-' {
            id_len += 1;
        } else {
            return false;
        }
    }
    id_len > 0
}

#[inline]
fn cmp_numeric_str(a: &str, b: &str) -> Ordering {
    let a_trim = a.trim_start_matches('0');
    let b_trim = b.trim_start_matches('0');
    a_trim
        .len()
        .cmp(&b_trim.len())
        .then_with(|| a_trim.cmp(b_trim))
}

fn cmp_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let x_num = x.bytes().all(|c| c.is_ascii_digit());
                let y_num = y.bytes().all(|c| c.is_ascii_digit());
                let ord = match (x_num, y_num) {
                    (true, true) => cmp_numeric_str(x, y),
                    (true, false) => Ordering::Less,
                    (false, true) => Ordering::Greater,
                    (false, false) => x.cmp(y),
                };
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

impl SemVer {
    /// Parses `"v1.2.3"` or `"1.2.3-beta.1+build.42"` per `SemVer` 2.0.0.
    ///
    /// # Errors
    /// Returns [`VersionError::InvalidSemVer`] if the string is not a valid semver triple.
    pub fn parse(raw: &str) -> Result<Self, VersionError> {
        let trimmed = raw.trim();
        let bytes = trimmed.as_bytes();
        let mut pos = usize::from(matches!(bytes.first(), Some(b'v' | b'V')));

        let major = parse_u64_prefix(bytes, &mut pos)
            .ok_or_else(|| VersionError::InvalidSemVer(raw.to_owned()))?;
        if bytes.get(pos) != Some(&b'.') {
            return Err(VersionError::InvalidSemVer(raw.to_owned()));
        }
        pos += 1;
        let minor = parse_u64_prefix(bytes, &mut pos)
            .ok_or_else(|| VersionError::InvalidSemVer(raw.to_owned()))?;
        if bytes.get(pos) != Some(&b'.') {
            return Err(VersionError::InvalidSemVer(raw.to_owned()));
        }
        pos += 1;
        let patch = parse_u64_prefix(bytes, &mut pos)
            .ok_or_else(|| VersionError::InvalidSemVer(raw.to_owned()))?;

        if pos == bytes.len() {
            return Ok(Self {
                major,
                minor,
                patch,
                pre: None,
            });
        }

        let mut pre = None;
        if bytes[pos] == b'-' {
            pos += 1;
            let pre_start = pos;
            let mut id_len = 0usize;
            while pos < bytes.len() && bytes[pos] != b'+' {
                let b = bytes[pos];
                if b == b'.' {
                    if id_len == 0 {
                        return Err(VersionError::InvalidSemVer(raw.to_owned()));
                    }
                    id_len = 0;
                } else if b.is_ascii_alphanumeric() || b == b'-' {
                    id_len += 1;
                } else {
                    return Err(VersionError::InvalidSemVer(raw.to_owned()));
                }
                pos += 1;
            }
            if id_len == 0 {
                return Err(VersionError::InvalidSemVer(raw.to_owned()));
            }
            pre = Some(trimmed[pre_start..pos].to_owned());
        }

        if pos < bytes.len() {
            if bytes[pos] != b'+' {
                return Err(VersionError::InvalidSemVer(raw.to_owned()));
            }
            // Validate build metadata (+...) per SemVer 2.0.0 §10.
            if !is_valid_dot_identifiers_bytes(&bytes[pos + 1..]) {
                return Err(VersionError::InvalidSemVer(raw.to_owned()));
            }
        }

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }

    /// Returns `true` if this version has a pre-release suffix.
    #[must_use]
    pub const fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }
}

impl std::fmt::Display for SemVer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(ref pre) = self.pre {
            write!(f, "-{pre}")?;
        }
        Ok(())
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then_with(|| self.minor.cmp(&other.minor))
            .then_with(|| self.patch.cmp(&other.patch))
            .then_with(|| match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // release > prerelease
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => cmp_prerelease(a, b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// One parsed release from GitHub Releases API JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: SemVer,
    pub tag_name: String,
    pub name: String,
    pub html_url: String,
    pub body: String,
    pub prerelease: bool,
    pub draft: bool,
}

/// Parses a GitHub Releases API JSON array (or single release object) without networking.
///
/// # Errors
/// Returns [`VersionError::Json`] if `json` is invalid JSON.
pub fn parse_github_releases_json(json: &str) -> Result<Vec<ReleaseInfo>, VersionError> {
    parse_github_releases_with_skipped(json).map(|(releases, _)| releases)
}

/// Like [`parse_github_releases_json`] but also returns one reason per release entry that was
/// skipped (missing `tag_name`, tag that is not a semantic version) so the update check can tell
/// the user why a release did not show up.
///
/// # Errors
/// Returns [`VersionError::Json`] for invalid JSON and [`VersionError::UnexpectedShape`] when the
/// document is neither an array nor an object.
pub fn parse_github_releases_with_skipped(
    json: &str,
) -> Result<(Vec<ReleaseInfo>, Vec<String>), VersionError> {
    let clean = json.strip_prefix('\u{FEFF}').unwrap_or(json);
    let val: Value = serde_json::from_str(clean)?;
    let items: &[Value] = match &val {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(_) => std::slice::from_ref(&val),
        _ => return Err(VersionError::UnexpectedShape),
    };
    let mut out = Vec::with_capacity(items.len());
    let mut skipped = Vec::new();
    for (i, item) in items.iter().enumerate() {
        let Some(tag) = item.get("tag_name").and_then(Value::as_str) else {
            skipped.push(format!("release #{} has no tag_name", i + 1));
            continue;
        };
        let Ok(version) = SemVer::parse(tag) else {
            skipped.push(format!("release tag `{tag}` is not a valid version"));
            continue;
        };
        let draft = item.get("draft").and_then(Value::as_bool).unwrap_or(false);
        let prerelease = item
            .get("prerelease")
            .and_then(Value::as_bool)
            .unwrap_or_else(|| version.is_prerelease());
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or(tag)
            .to_owned();
        let html_url = item
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let body = item
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        out.push(ReleaseInfo {
            version,
            tag_name: tag.to_owned(),
            name,
            html_url,
            body,
            prerelease,
            draft,
        });
    }
    Ok((out, skipped))
}

/// Persistent update-check state supporting channel selection, skip-version, remind-later, and
/// rate limiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCheckState {
    pub channel: ReleaseChannel,
    pub skipped_version: Option<SemVer>,
    pub remind_after_epoch_sec: u64,
    pub last_check_epoch_sec: u64,
    /// Minimum seconds between network checks (default 24 hours = `86_400`).
    pub min_check_interval_sec: u64,
}

impl Default for UpdateCheckState {
    fn default() -> Self {
        Self {
            channel: ReleaseChannel::Stable,
            skipped_version: None,
            remind_after_epoch_sec: 0,
            last_check_epoch_sec: 0,
            min_check_interval_sec: 86_400,
        }
    }
}

impl UpdateCheckState {
    /// Returns `true` if rate limit and remind-later window allow checking now.
    #[must_use]
    pub const fn should_check(&self, now_epoch_sec: u64) -> bool {
        now_epoch_sec >= self.remind_after_epoch_sec
            && (self.last_check_epoch_sec == 0
                || now_epoch_sec.saturating_sub(self.last_check_epoch_sec)
                    >= self.min_check_interval_sec)
    }

    /// Defers prompts by `delay_sec` ("Remind me later").
    pub fn remind_later(&mut self, now_epoch_sec: u64, delay_sec: u64) {
        self.remind_after_epoch_sec = now_epoch_sec.saturating_add(delay_sec);
    }

    /// Marks `version` as permanently skipped ("Skip this version").
    pub fn skip_version(&mut self, version: SemVer) {
        self.skipped_version = Some(version);
    }

    /// Picks the newest eligible update strictly greater than `current` matching `self.channel`
    /// and strictly newer than any skipped version.
    #[must_use]
    pub fn find_update<'a>(
        &self,
        current: &SemVer,
        releases: &'a [ReleaseInfo],
    ) -> Option<&'a ReleaseInfo> {
        releases
            .iter()
            .filter(|r| !r.draft)
            .filter(|r| self.channel == ReleaseChannel::PreRelease || !r.prerelease)
            .filter(|r| &r.version > current)
            .filter(|r| self.skipped_version.as_ref().is_none_or(|s| &r.version > s))
            .max_by(|a, b| a.version.cmp(&b.version))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_validates_build_metadata_and_releases_accepts_bom() {
        assert!(SemVer::parse("1.2.3+build.42-sha").is_ok());
        assert!(SemVer::parse("1.2.3+").is_err());
        assert!(SemVer::parse("1.2.3+bad..build").is_err());
        assert!(SemVer::parse("1.2.3+bad build").is_err());
        assert!(SemVer::parse("1.2.3+a+b").is_err());

        let bom_json = "\u{FEFF}{\"tag_name\":\"v2.0.0\",\"name\":\"v2.0.0\"}";
        let (releases, skipped) = parse_github_releases_with_skipped(bom_json).expect("bom parse");
        assert_eq!(skipped, Vec::<String>::new());
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].version, SemVer::parse("2.0.0").expect("semver"));
    }
}
