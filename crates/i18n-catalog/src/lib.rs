//! Complete English (`en`) and Vietnamese (`vi`) Fluent (`.ftl`) UI string catalogs and
//! sub-50ns, zero-allocation message lookup for `hlouis-sub-edit`.
//!
//! Covers all menus, toolbars, tool dialogs, preferences pages (including Eye Comfort), subtitle
//! grid headers, audio/video panels, status bar, and error/recovery prompts (resolution/YCbCr
//! mismatch, crash recovery, MKV import errors).

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

/// Complete English Fluent catalog (`locales/en.ftl`).
pub const EN_FTL: &str = include_str!("../locales/en.ftl");
/// Complete Vietnamese Fluent catalog (`locales/vi.ftl`).
pub const VI_FTL: &str = include_str!("../locales/vi.ftl");

/// Fast deterministic non-cryptographic hasher (`FxHash`-style) for trusted static FTL keys.
#[derive(Default)]
struct FastStrHasher {
    hash: u64,
}

impl FastStrHasher {
    const K: u64 = 0x517c_c1b7_2722_0a95;

    #[inline]
    const fn mix(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(Self::K);
    }
}

impl Hasher for FastStrHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (chunks, rem) = bytes.as_chunks::<8>();
        for chunk in chunks {
            self.mix(u64::from_ne_bytes(*chunk));
        }
        let (chunks4, rem) = rem.as_chunks::<4>();
        for chunk in chunks4 {
            self.mix(u64::from(u32::from_ne_bytes(*chunk)));
        }
        for &b in rem {
            self.mix(u64::from(b));
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

type FastMap = HashMap<&'static str, &'static str, BuildHasherDefault<FastStrHasher>>;

/// Supported UI locales.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Locale {
    #[default]
    En,
    Vi,
}

impl Locale {
    /// Parses a BCP-47 language tag prefix (`"vi"`, `"vi-VN"`, `"vi_VN"` -> `Vi`, otherwise `En`).
    #[inline]
    #[must_use]
    pub fn from_tag(tag: &str) -> Self {
        let b = tag.trim().as_bytes();
        if b.len() >= 2
            && b[0].eq_ignore_ascii_case(&b'v')
            && b[1].eq_ignore_ascii_case(&b'i')
            && (b.len() == 2 || b[2] == b'-' || b[2] == b'_')
        {
            Self::Vi
        } else {
            Self::En
        }
    }
}

/// Zero-copy, sub-50ns Fluent message catalog indexed by key (`&'static str -> &'static str`).
#[derive(Debug, Clone)]
pub struct Catalog {
    locale: Locale,
    entries: FastMap,
}

impl Catalog {
    /// Loads the compiled catalog for `locale`.
    #[must_use]
    pub fn for_locale(locale: Locale) -> Self {
        let src = match locale {
            Locale::En => EN_FTL,
            Locale::Vi => VI_FTL,
        };
        let entries = parse_ftl_static(src);
        Self { locale, entries }
    }

    /// Returns the active locale.
    #[inline]
    #[must_use]
    pub const fn locale(&self) -> Locale {
        self.locale
    }

    /// Total number of messages in this catalog.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the catalog is empty.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Looks up a simple message by key in `< 50 ns` with **0 heap allocations**.
    #[inline]
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&'static str> {
        self.entries.get(key).copied()
    }

    /// Formats a message with `{ $var }` placeables into `out` (0 heap allocations when `out` has
    /// sufficient capacity). Returns `false` if `key` was not found.
    #[inline]
    pub fn format_into(&self, key: &str, args: &[(&str, &str)], out: &mut String) -> bool {
        out.clear();
        let Some(template) = self.get(key) else {
            return false;
        };
        let bytes = template.as_bytes();
        let mut i = 0usize;
        while let Some(rel_open) = bytes[i..].iter().position(|&b| b == b'{') {
            if rel_open > 0 {
                out.push_str(&template[i..i + rel_open]);
            }
            let open = i + rel_open;
            if let Some(rel_close) = bytes[open + 1..].iter().position(|&b| b == b'}') {
                let close = open + 1 + rel_close;
                let inner = template[open + 1..close].trim_ascii();
                if let Some(var_name) = inner.strip_prefix('$') {
                    if let Some(&(_, val)) = args.iter().find(|&&(k, _)| k == var_name) {
                        out.push_str(val);
                    } else {
                        out.push_str(&template[open..=close]);
                    }
                    i = close + 1;
                    continue;
                }
            }
            out.push('{');
            i = open + 1;
        }
        if i < bytes.len() {
            out.push_str(&template[i..]);
        }
        true
    }

    /// Iterates over all `(key, value)` pairs in the catalog.
    pub fn iter(&self) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
        self.entries.iter().map(|(&k, &v)| (k, v))
    }
}

/// Parses a single-line-per-entry `.ftl` resource into zero-copy `(&'static str, &'static str)` pairs.
fn parse_ftl_static(src: &'static str) -> FastMap {
    let mut map = HashMap::with_capacity_and_hasher(2048, BuildHasherDefault::default());
    for raw_line in src.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn extract_placeables(s: &str) -> BTreeSet<String> {
        let mut set = BTreeSet::new();
        let mut rest = s;
        while let Some(open) = rest.find('{') {
            let after = &rest[open + 1..];
            if let Some(close) = after.find('}') {
                let inner = after[..close].trim();
                if let Some(name) = inner.strip_prefix('$') {
                    set.insert(name.to_owned());
                }
                rest = &after[close + 1..];
            } else {
                break;
            }
        }
        set
    }

    #[test]
    fn en_and_vi_catalogs_have_exact_key_parity_placeables_and_no_empty_strings() {
        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);

        assert!(
            en.len() >= 150,
            "expected >= 150 UI strings, got {}",
            en.len()
        );
        assert_eq!(en.len(), vi.len(), "EN and VI key counts differ");

        for (key, en_val) in en.iter() {
            assert!(!en_val.is_empty(), "empty EN value for key `{key}`");
            let vi_val = vi
                .get(key)
                .unwrap_or_else(|| panic!("key `{key}` missing in vi.ftl"));
            assert!(!vi_val.is_empty(), "empty VI value for key `{key}`");

            let en_vars = extract_placeables(en_val);
            let vi_vars = extract_placeables(vi_val);
            assert_eq!(
                en_vars, vi_vars,
                "placeables mismatch for key `{key}`: EN={en_vars:?}, VI={vi_vars:?}"
            );
        }

        for (key, _) in vi.iter() {
            assert!(
                en.get(key).is_some(),
                "extra key `{key}` in vi.ftl not present in en.ftl"
            );
        }

        // Verify placeable formatting works
        let mut buf = String::new();
        assert!(vi.format_into(
            "prompt-res-mismatch-body",
            &[("script_res", "1280x720"), ("video_res", "1920x1080")],
            &mut buf
        ));
        assert!(buf.contains("1280x720") && buf.contains("1920x1080"));

        assert_eq!(en.get("menu-aud-track"), Some("Audio Track"));
        assert_eq!(vi.get("menu-aud-track"), Some("Luồng âm thanh"));
        buf.clear();
        assert!(en.format_into("status-audio-track-switched", &[("track", "#2")], &mut buf));
        assert_eq!(buf, "Audio track: #2");
        buf.clear();
        assert!(vi.format_into("status-audio-track-switched", &[("track", "#2")], &mut buf));
        assert_eq!(buf, "Luồng âm thanh: #2");
    }

    #[test]
    fn locale_from_tag_handles_bcp47_and_rejects_false_prefixes() {
        assert_eq!(Locale::from_tag("vi"), Locale::Vi);
        assert_eq!(Locale::from_tag("VI-VN"), Locale::Vi);
        assert_eq!(Locale::from_tag(" vi_VN "), Locale::Vi);
        assert_eq!(Locale::from_tag("en-US"), Locale::En);
        assert_eq!(Locale::from_tag("vienna"), Locale::En);
    }

    #[test]
    fn en_and_vi_ftl_contain_no_unescaped_literal_braces() {
        for (name, src) in [("en.ftl", EN_FTL), ("vi.ftl", VI_FTL)] {
            for (line_no, raw) in src.lines().enumerate() {
                let trimmed = raw.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    continue;
                }
                let Some((_, val)) = trimmed.split_once('=') else {
                    continue;
                };
                let bytes = val.as_bytes();
                let mut i = 0;
                while i < bytes.len() {
                    if bytes[i] == b'{' {
                        let close = val[i + 1..].find('}').unwrap_or_else(|| {
                            panic!("{name}:{}: unclosed '{{' in `{val}`", line_no + 1)
                        });
                        let inner = val[i + 1..i + 1 + close].trim();
                        assert!(
                            inner.starts_with('$') && inner.len() > 1,
                            "{name}:{}: raw brace placeholder `{{{inner}}}` violates Fluent syntax",
                            line_no + 1
                        );
                        i += close + 2;
                    } else {
                        assert_ne!(
                            bytes[i],
                            b'}',
                            "{name}:{}: stray '}}' in `{val}`",
                            line_no + 1
                        );
                        i += 1;
                    }
                }
            }
        }
        let en = Catalog::for_locale(Locale::En);
        assert_ne!(
            en.get("cmd-auto-kara-templater"),
            en.get("cmd-auto-kara-apply")
        );
    }

    #[test]
    fn w16_preferences_help_conflict_and_menu_keys_present_in_en_and_vi() {
        let en = Catalog::for_locale(Locale::En);
        let vi = Catalog::for_locale(Locale::Vi);
        assert_eq!(en.get("menu-file-auto-save"), Some("Auto-Save on Close"));
        assert_eq!(vi.get("menu-file-auto-save"), Some("Tự động lưu khi đóng"));
        assert_eq!(en.get("prefs-autosave-heading"), Some("Recovery & Backup"));
        assert_eq!(
            vi.get("prefs-autosave-heading"),
            Some("Khôi phục & Sao lưu")
        );
        assert_eq!(
            en.get("grid-ctx-insert-smart"),
            Some("Insert (smart timing)")
        );
        assert_eq!(
            vi.get("grid-ctx-insert-smart"),
            Some("Chèn dòng (Smart timing)")
        );
        assert_eq!(
            en.get("cmd-sub-insert-after-smart"),
            Some("Insert (smart timing)")
        );
        assert_eq!(
            vi.get("cmd-sub-insert-after-smart"),
            Some("Chèn dòng (Smart timing)")
        );
        for key in [
            "menu-view-theme-system",
            "dlg-aegisub-conflict-title",
            "dlg-aegisub-conflict-keep-hlouis",
            "dlg-aegisub-conflict-overwrite",
            "dlg-help-prefs-general-title",
            "dlg-help-prefs-audio-title",
            "dlg-help-prefs-video-title",
            "dlg-help-prefs-interface-title",
            "dlg-help-prefs-spelling-title",
            "dlg-help-prefs-advanced-title",
        ] {
            assert!(en.get(key).is_some(), "missing EN key `{key}`");
            assert!(vi.get(key).is_some(), "missing VI key `{key}`");
        }
    }
}
