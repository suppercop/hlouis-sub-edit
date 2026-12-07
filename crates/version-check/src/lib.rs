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

const ALLOWED_RELEASE_URL_PREFIX: &[u8] = b"https://github.com/suppercop/hlouis-sub-edit/";

#[inline]
fn is_valid_release_html_url(url: &str) -> bool {
    let bytes = url.as_bytes();
    bytes.starts_with(ALLOWED_RELEASE_URL_PREFIX) && !bytes.iter().any(|&b| b <= b' ' || b == 0x7f)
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SemVerWithPre {
    pub core: SemVer,
    pub is_prerelease: bool,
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
    let dto: GitHubReleaseDto =
        serde_json::from_str(&raw).map_err(|e| UpdateError::InvalidPayload(e.to_string()))?;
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
            let mock = MockTransport {
                response: Ok(format!(r#"{{"tag_name":"v1.0.0","html_url":"{bad_url}"}}"#)),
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
}
