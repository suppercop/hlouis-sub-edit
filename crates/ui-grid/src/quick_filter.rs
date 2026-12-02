//! Fast case-insensitive substring matching for the subtitle grid quick-filter bar.
//!
//! Uses a pre-compiled case-insensitive Boyer-Moore-Horspool (BMH) skip table for ASCII needles
//! (jumping up to `needle.len()` bytes per step with zero per-row allocations) and falls back to
//! Unicode `to_lowercase().contains()` only when the needle itself contains non-ASCII characters.

/// Pre-compiled case-insensitive substring needle for quick-filter scans.
#[derive(Debug, Clone)]
pub(crate) enum FilterNeedle {
    /// ASCII needle matched via case-insensitive Boyer-Moore-Horspool (0 allocations per row).
    Ascii(Box<AsciiBmhNeedle>),
    /// Non-ASCII UTF-8 needle (already lowercased).
    Utf8(String),
}

#[derive(Debug, Clone)]
pub(crate) struct AsciiBmhNeedle {
    lower: Vec<u8>,
    skip: [u8; 256],
    last_byte: u8,
    last_is_alpha: bool,
}

impl AsciiBmhNeedle {
    fn new(lower_ascii: &str) -> Self {
        let lower = lower_ascii.as_bytes().to_vec();
        let nlen = lower.len();
        #[allow(clippy::cast_possible_truncation)]
        let default_skip = nlen.min(255) as u8;
        let mut skip = [default_skip; 256];
        for (k, &b) in lower[..nlen - 1].iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let shift = (nlen - 1 - k).min(255) as u8;
            skip[usize::from(b)] = shift;
            if b.is_ascii_lowercase() {
                skip[usize::from(b - 32)] = shift;
            }
        }
        let last_byte = lower[nlen - 1];
        let last_is_alpha = last_byte.is_ascii_lowercase();
        Self {
            lower,
            skip,
            last_byte,
            last_is_alpha,
        }
    }

    #[inline]
    pub(crate) fn matches(&self, haystack: &str) -> bool {
        let hb = haystack.as_bytes();
        let nlen = self.lower.len();
        if nlen > hb.len() {
            return false;
        }
        let last = nlen - 1;
        let limit = hb.len() - nlen;
        let prefix = &self.lower[..last];
        let last_byte = self.last_byte;
        let mut i = 0usize;
        if self.last_is_alpha {
            while i <= limit {
                let b = hb[i + last];
                if (b | 0x20) == last_byte && hb[i..i + last].eq_ignore_ascii_case(prefix) {
                    return true;
                }
                i += usize::from(self.skip[usize::from(b)]);
            }
        } else {
            while i <= limit {
                let b = hb[i + last];
                if b == last_byte && hb[i..i + last].eq_ignore_ascii_case(prefix) {
                    return true;
                }
                i += usize::from(self.skip[usize::from(b)]);
            }
        }
        false
    }
}

impl FilterNeedle {
    /// Compiles a raw filter input string (trims whitespace; returns `None` if empty).
    #[must_use]
    pub(crate) fn compile(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_lowercase();
        if lower.is_ascii() {
            Some(Self::Ascii(Box::new(AsciiBmhNeedle::new(&lower))))
        } else {
            Some(Self::Utf8(lower))
        }
    }

    #[inline]
    #[must_use]
    pub(crate) fn matches(&self, haystack: &str) -> bool {
        match self {
            Self::Ascii(bmh) => bmh.matches(haystack),
            Self::Utf8(lower) => haystack.to_lowercase().contains(lower.as_str()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn naive_contains_icase(haystack: &str, needle: &str) -> bool {
        let t = needle.trim();
        if t.is_empty() {
            return true;
        }
        haystack.to_lowercase().contains(&t.to_lowercase())
    }

    #[test]
    fn bmh_matches_naive_across_ascii_mixed_case_and_edge_cases() {
        let haystacks = [
            "",
            "a",
            "A",
            "Sample subtitle dialogue line #12345",
            r"{\an5\blur1}Sample subtitle DIALOGUE LINE #123",
            "aaaaaaaaaaab",
            "ABABABABABC",
            "Tiếng Việt dialogue line #99",
            "0123456789!@#$%^&*()",
        ];
        let needles = [
            "",
            "   ",
            "a",
            "A",
            "b",
            "z",
            "dialogue line #123",
            "DIALOGUE LINE #123",
            "DiAlOgUe LiNe #123",
            "sample subtitle",
            "#12345",
            "aaaab",
            "ababc",
            "tiếng việt",
            "TIẾNG VIỆT",
            "!@#$%",
            "this needle is much longer than every haystack in this list by far",
        ];

        for &h in &haystacks {
            for &n in &needles {
                let expected = naive_contains_icase(h, n);
                let got = FilterNeedle::compile(n).is_none_or(|compiled| compiled.matches(h));
                assert_eq!(got, expected, "mismatch for haystack={h:?}, needle={n:?}");
            }
        }
    }

    #[test]
    fn bmh_handles_very_long_ascii_needle_over_255_bytes() {
        let long_needle = "AbCdEfGh".repeat(40); // 320 bytes > 255
        let haystack = format!("prefix {} suffix", long_needle.to_lowercase());
        let compiled = FilterNeedle::compile(&long_needle).expect("compiled");
        assert!(compiled.matches(&haystack));
        assert!(!compiled.matches("prefix short suffix"));
    }
}
