//! Fluent localization loader and English/Vietnamese message bundles.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

use fluent::{FluentArgs, FluentBundle, FluentResource, FluentValue};
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use thiserror::Error;
use unic_langid::LanguageIdentifier;

const EN_FTL: &str = include_str!("../locales/en/main.ftl");
const VI_FTL: &str = include_str!("../locales/vi/main.ftl");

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
        for &b in rem {
            self.mix(u64::from(b));
        }
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.mix(i as u64);
    }
}

type PlainMap = HashMap<&'static str, &'static str, BuildHasherDefault<FastStrHasher>>;

/// Supported UI languages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Locale {
    #[default]
    En,
    Vi,
}

impl Locale {
    /// BCP-47 language code.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Vi => "vi",
        }
    }

    /// Parses a language code (`"en"`, `"en_US"`, `"en-US"`, `"vi"`, `"vi_VN"`, `"vi-VN"`).
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        let b = code.trim().as_bytes();
        if b.len() >= 2 && (b.len() == 2 || b[2] == b'-' || b[2] == b'_') {
            if b[0].eq_ignore_ascii_case(&b'e') && b[1].eq_ignore_ascii_case(&b'n') {
                return Some(Self::En);
            }
            if b[0].eq_ignore_ascii_case(&b'v') && b[1].eq_ignore_ascii_case(&b'i') {
                return Some(Self::Vi);
            }
        }
        None
    }
}

/// Errors produced while initializing Fluent bundles.
#[derive(Debug, Error)]
pub enum I18nError {
    #[error("invalid language identifier `{0}`: {1}")]
    InvalidLangId(String, #[source] unic_langid::LanguageIdentifierError),
    #[error("failed to parse Fluent resource for `{locale}` ({count} syntax error(s))")]
    ParseResource { locale: &'static str, count: usize },
    #[error("failed to register Fluent resource for `{locale}` ({count} conflict(s))")]
    AddResource { locale: &'static str, count: usize },
}

/// Runtime localization catalog supporting instant locale switching.
pub struct I18n {
    locale: Locale,
    en_bundle: FluentBundle<FluentResource>,
    vi_bundle: FluentBundle<FluentResource>,
    en_plain: PlainMap,
    vi_plain: PlainMap,
}

impl I18n {
    /// Builds the localization catalog with embedded English and Vietnamese resources.
    ///
    /// # Errors
    /// Returns [`I18nError`] if parsing the bundled Fluent resource fails.
    pub fn new(locale: Locale) -> Result<Self, I18nError> {
        let en_bundle = build_bundle("en", EN_FTL)?;
        let vi_bundle = build_bundle("vi", VI_FTL)?;
        let en_plain = build_plain_cache(EN_FTL);
        let vi_plain = build_plain_cache(VI_FTL);
        Ok(Self {
            locale,
            en_bundle,
            vi_bundle,
            en_plain,
            vi_plain,
        })
    }

    /// Active locale.
    #[must_use]
    pub const fn locale(&self) -> Locale {
        self.locale
    }

    /// Switches active locale at runtime without restarting.
    pub fn set_locale(&mut self, locale: Locale) {
        self.locale = locale;
    }

    /// Zero-allocation lookup for plain (non-parameterized) messages.
    /// Returns `None` if the key does not exist or contains Fluent placeables.
    #[inline]
    #[must_use]
    pub fn tr_plain(&self, key: &str) -> Option<&'static str> {
        let primary = match self.locale {
            Locale::En => &self.en_plain,
            Locale::Vi => &self.vi_plain,
        };
        if let Some(&text) = primary.get(key) {
            return Some(text);
        }
        if self.locale != Locale::En {
            return self.en_plain.get(key).copied();
        }
        None
    }

    /// Looks up a plain message by key, falling back to English, then to the key string.
    #[must_use]
    pub fn tr(&self, key: &str) -> String {
        if let Some(plain) = self.tr_plain(key) {
            return plain.to_owned();
        }
        self.tr_with_args(key, None)
    }

    /// Looks up a parameterized message by key.
    #[must_use]
    pub fn tr_args(&self, key: &str, args: &[(&str, FluentValue<'_>)]) -> String {
        let mut fluent_args = FluentArgs::with_capacity(args.len());
        for (name, value) in args {
            fluent_args.set(*name, value.clone());
        }
        self.tr_with_args(key, Some(&fluent_args))
    }

    fn tr_with_args(&self, key: &str, args: Option<&FluentArgs<'_>>) -> String {
        let primary = match self.locale {
            Locale::En => &self.en_bundle,
            Locale::Vi => &self.vi_bundle,
        };
        if let Some(text) = format_from_bundle(primary, key, args) {
            return text;
        }
        if self.locale != Locale::En
            && let Some(text) = format_from_bundle(&self.en_bundle, key, args)
        {
            return text;
        }
        key.to_owned()
    }
}

fn build_plain_cache(source: &'static str) -> PlainMap {
    let mut map = HashMap::with_capacity_and_hasher(128, BuildHasherDefault::default());
    let mut cur_plain: Option<(&'static str, &'static str)> = None;
    for raw_line in source.lines() {
        let trimmed_start = raw_line.trim_start();
        if trimmed_start.is_empty() || trimmed_start.starts_with('#') {
            continue;
        }
        if raw_line.len() > trimmed_start.len() {
            // Multiline continuation belongs to the previous message; delegate it to FluentBundle.
            cur_plain = None;
            continue;
        }
        if let Some((k, v)) = cur_plain.take() {
            map.insert(k, v);
        }
        if let Some((k, v)) = raw_line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if !key.is_empty() && !val.is_empty() && !val.as_bytes().contains(&b'{') {
                cur_plain = Some((key, val));
            }
        }
    }
    if let Some((k, v)) = cur_plain.take() {
        map.insert(k, v);
    }
    map
}

fn build_bundle(
    locale: &'static str,
    source: &'static str,
) -> Result<FluentBundle<FluentResource>, I18nError> {
    let lang_id: LanguageIdentifier = locale
        .parse()
        .map_err(|err| I18nError::InvalidLangId(locale.to_owned(), err))?;
    let resource = FluentResource::try_new(source.to_owned()).map_err(|(_res, errs)| {
        I18nError::ParseResource {
            locale,
            count: errs.len(),
        }
    })?;
    let mut bundle = FluentBundle::new(vec![lang_id]);
    // Disable Unicode bidi isolation marks around interpolated numbers/strings inside UI labels.
    bundle.set_use_isolating(false);
    bundle
        .add_resource(resource)
        .map_err(|errs| I18nError::AddResource {
            locale,
            count: errs.len(),
        })?;
    Ok(bundle)
}

fn format_from_bundle(
    bundle: &FluentBundle<FluentResource>,
    key: &str,
    args: Option<&FluentArgs<'_>>,
) -> Option<String> {
    let msg = bundle.get_message(key)?;
    let pattern = msg.value()?;
    let mut errors = Vec::new();
    let formatted = bundle.format_pattern(pattern, args, &mut errors);
    debug_assert!(
        errors.is_empty(),
        "Fluent formatting error(s) for key `{key}`: {errors:?}"
    );
    Some(formatted.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn extract_keys(ftl: &str) -> BTreeSet<String> {
        ftl.lines()
            .filter_map(|line| {
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') {
                    return None;
                }
                trimmed.split_once('=').map(|(k, _)| k.trim().to_owned())
            })
            .collect()
    }

    #[test]
    fn bundles_parse_and_have_key_parity() {
        let i18n = I18n::new(Locale::En).expect("en/vi bundles must parse cleanly");
        let en_keys = extract_keys(EN_FTL);
        let vi_keys = extract_keys(VI_FTL);
        assert_eq!(
            en_keys, vi_keys,
            "en and vi FTL files must contain identical keys"
        );
        assert!(!en_keys.is_empty());

        for key in &en_keys {
            assert!(
                i18n.en_bundle.has_message(key),
                "missing key `{key}` in en bundle"
            );
            assert!(
                i18n.vi_bundle.has_message(key),
                "missing key `{key}` in vi bundle"
            );
        }
    }

    #[test]
    fn tr_plain_fast_path_matches_fluent_bundle_for_all_plain_keys() {
        let mut i18n = I18n::new(Locale::En).expect("init i18n");
        for (&key, &plain) in &i18n.en_plain {
            let formatted = format_from_bundle(&i18n.en_bundle, key, None)
                .unwrap_or_else(|| panic!("missing EN bundle key `{key}`"));
            assert_eq!(plain, formatted, "EN tr_plain mismatch for `{key}`");
            assert_eq!(i18n.tr_plain(key), Some(plain));
        }
        i18n.set_locale(Locale::Vi);
        for (&key, &plain) in &i18n.vi_plain {
            let formatted = format_from_bundle(&i18n.vi_bundle, key, None)
                .unwrap_or_else(|| panic!("missing VI bundle key `{key}`"));
            assert_eq!(plain, formatted, "VI tr_plain mismatch for `{key}`");
            assert_eq!(i18n.tr_plain(key), Some(plain));
        }
    }

    #[test]
    fn runtime_switch_and_args_formatting() {
        let mut i18n = I18n::new(Locale::En).expect("init i18n");
        assert_eq!(i18n.tr("theme-light"), "Light");
        assert_eq!(i18n.tr_plain("theme-light"), Some("Light"));
        let en_idx = i18n.tr_args("status-indexing", &[("percent", FluentValue::from(42))]);
        assert!(
            en_idx.contains("42%"),
            "unexpected formatted string: {en_idx}"
        );

        i18n.set_locale(Locale::Vi);
        assert_eq!(i18n.tr("theme-light"), "Sáng");
        let vi_idx = i18n.tr_args("status-indexing", &[("percent", FluentValue::from(75))]);
        assert!(
            vi_idx.contains("75%"),
            "unexpected formatted string: {vi_idx}"
        );

        assert_eq!(Locale::from_code("en_US"), Some(Locale::En));
        assert_eq!(Locale::from_code("vi-VN"), Some(Locale::Vi));
        assert_eq!(Locale::from_code("fr"), None);
    }

    #[cfg(debug_assertions)]
    #[test]
    #[should_panic(expected = "Fluent formatting error")]
    fn bad_arg_name_triggers_debug_assert() {
        let i18n = I18n::new(Locale::En).expect("init i18n");
        let _ = i18n.tr_args("status-indexing", &[("wrong_arg", FluentValue::from(42))]);
    }

    #[test]
    fn h07_13_build_plain_cache_skips_multiline_entries() {
        let sample = "\
single-plain = Ready
multi-inline = First line
    Second line
after-multi = Done
";
        let plain = build_plain_cache(sample);
        assert_eq!(plain.get("single-plain").copied(), Some("Ready"));
        assert_eq!(
            plain.get("multi-inline").copied(),
            None,
            "multiline FTL entry must not be truncated into single-line plain cache"
        );
        assert_eq!(plain.get("after-multi").copied(), Some("Done"));
    }
}
