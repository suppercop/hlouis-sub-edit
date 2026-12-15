//! Fast-path zero-validation byte-level helpers on [`AssEvent`] for hot cross-crate loops
//! (style counting, quick select, select lines, style sort, rename propagation, diagnostics,
//! and zero-alloc `&str` field setters).

use crate::model::{
    AssEvent, CLEAN_TEXT_NO_CRLF, CsvField, HAS_EXTRADATA_PREFIX, SmallStr, extradata_prefix_flag,
};

#[inline]
fn small_str_bytes(s: &SmallStr) -> &[u8] {
    match s {
        SmallStr::Inline { len, buf } => &buf[..usize::from(*len)],
        SmallStr::Heap(h) => h.as_bytes(),
    }
}

#[inline]
fn small_str_eq(s: &SmallStr, other: &str) -> bool {
    let ob = other.as_bytes();
    let sb = small_str_bytes(s);
    sb.len() == ob.len() && sb == ob
}

#[inline]
fn small_str_eq_ignore_ascii_case(s: &SmallStr, other: &str) -> bool {
    let ob = other.as_bytes();
    let sb = small_str_bytes(s);
    sb.len() == ob.len() && sb.eq_ignore_ascii_case(ob)
}

#[inline]
fn strip_star_bytes(mut b: &[u8]) -> &[u8] {
    while let Some((&b'*', rest)) = b.split_first() {
        b = rest;
    }
    b
}

impl AssEvent {
    /// Sets `style` directly from `&str` without allocating an intermediate `String` for short
    /// inline style names (<= 22 UTF-8 bytes).
    #[inline]
    pub fn set_style_str(&mut self, value: &str) {
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.style = SmallStr::from_str_slice(value);
        self.update_csv_clean_after(dirty, CsvField::Style);
        if self.raw_line.is_some() {
            self.raw_line = None;
        }
    }

    /// Sets `name` (Actor) directly from `&str` without allocating an intermediate `String` for
    /// short inline names (<= 22 UTF-8 bytes).
    #[inline]
    pub fn set_name_str(&mut self, value: &str) {
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.name = SmallStr::from_str_slice(value);
        self.update_csv_clean_after(dirty, CsvField::Name);
        if self.raw_line.is_some() {
            self.raw_line = None;
        }
    }

    /// Sets `effect` directly from `&str` without allocating an intermediate `String` for short
    /// inline effects (<= 22 UTF-8 bytes).
    #[inline]
    pub fn set_effect_str(&mut self, value: &str) {
        let dirty = crate::serializer::has_csv_forbidden(value.as_bytes());
        self.effect = SmallStr::from_str_slice(value);
        self.update_csv_clean_after(dirty, CsvField::Effect);
        if self.raw_line.is_some() {
            self.raw_line = None;
        }
    }

    /// Sets `text` directly from `&str`, reusing the existing `String` capacity when possible.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub fn set_text_str(&mut self, value: &str) {
        self.set_text_str_with_prefix_flag(value, extradata_prefix_flag(value));
    }

    #[inline(always)]
    #[allow(clippy::inline_always)]
    fn replace_text_buf(&mut self, value: &str) {
        if self.text.capacity() >= value.len() {
            // Fast in-place copy avoiding reallocation checks when existing buffer fits.
            self.text.clear();
            self.text.push_str(value);
        } else {
            value.clone_into(&mut self.text);
        }
        if self.raw_line.is_some() {
            self.raw_line = None;
        }
    }

    /// Sets `text` when the caller has already computed `HAS_EXTRADATA_PREFIX` for `value`.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn set_text_str_with_prefix_flag(&mut self, value: &str, prefix_flag: u8) {
        self.replace_text_buf(value);
        self.clean_flags =
            (self.clean_flags & !(CLEAN_TEXT_NO_CRLF | HAS_EXTRADATA_PREFIX)) | prefix_flag;
    }

    /// Zero-scan fast path when neither `self` nor `value` carries a `{=` extradata prefix.
    #[inline(always)]
    #[allow(clippy::inline_always)]
    pub(crate) fn set_text_str_no_extradata(&mut self, value: &str) {
        self.replace_text_buf(value);
        self.clean_flags &= !CLEAN_TEXT_NO_CRLF;
    }

    /// Returns the raw UTF-8 bytes of `style` without re-validating UTF-8 on inline `SmallStr`.
    #[inline]
    #[must_use]
    pub fn style_bytes(&self) -> &[u8] {
        small_str_bytes(&self.style)
    }

    /// Returns the raw UTF-8 bytes of `name` (Actor) without re-validating UTF-8 on inline `SmallStr`.
    #[inline]
    #[must_use]
    pub fn name_bytes(&self) -> &[u8] {
        small_str_bytes(&self.name)
    }

    /// Returns the raw UTF-8 bytes of `effect` without re-validating UTF-8 on inline `SmallStr`.
    #[inline]
    #[must_use]
    pub fn effect_bytes(&self) -> &[u8] {
        small_str_bytes(&self.effect)
    }

    /// Exact byte-level equality against `style` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn style_eq(&self, other: &str) -> bool {
        small_str_eq(&self.style, other)
    }

    /// ASCII case-insensitive equality against `style` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn style_eq_ignore_ascii_case(&self, other: &str) -> bool {
        small_str_eq_ignore_ascii_case(&self.style, other)
    }

    /// Exact byte-level equality against `name` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn name_eq(&self, other: &str) -> bool {
        small_str_eq(&self.name, other)
    }

    /// ASCII case-insensitive equality against `name` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn name_eq_ignore_ascii_case(&self, other: &str) -> bool {
        small_str_eq_ignore_ascii_case(&self.name, other)
    }

    /// Exact byte-level equality against `effect` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn effect_eq(&self, other: &str) -> bool {
        small_str_eq(&self.effect, other)
    }

    /// ASCII case-insensitive equality against `effect` (length-first, zero UTF-8 re-validation).
    #[inline]
    #[must_use]
    pub fn effect_eq_ignore_ascii_case(&self, other: &str) -> bool {
        small_str_eq_ignore_ascii_case(&self.effect, other)
    }

    /// Compares this event's `style` (ignoring leading `*`) ASCII case-insensitively against
    /// `target_trimmed` without re-validating inline UTF-8.
    #[inline]
    #[must_use]
    pub fn style_matches_ignore_ascii_case(&self, target_trimmed: &str) -> bool {
        let a = strip_star_bytes(self.style_bytes());
        let b = target_trimmed.as_bytes();
        a.len() == b.len() && a.eq_ignore_ascii_case(b)
    }

    /// Clones this event with `raw_line` cleared and optional replacement `style` / `text`,
    /// avoiding wasted heap allocations for `raw_line` and replaced `text`/`style` fields.
    #[inline]
    #[must_use]
    pub fn clone_with_edits(&self, new_style: Option<&str>, new_text: Option<String>) -> Self {
        Self {
            stable_id: self.stable_id,
            kind: self.kind,
            clean_flags: match new_text.as_deref() {
                Some(t) => extradata_prefix_flag(t),
                None if new_style.is_some() => self.clean_flags & HAS_EXTRADATA_PREFIX,
                None => self.clean_flags,
            },
            layer: self.layer,
            start: self.start,
            end: self.end,
            style: match new_style {
                Some(s) => SmallStr::from_str_slice(s),
                None => self.style.clone(),
            },
            name: self.name.clone(),
            margin_l: self.margin_l,
            margin_r: self.margin_r,
            margin_v: self.margin_v,
            effect: self.effect.clone(),
            text: match new_text {
                Some(t) => t,
                None => self.text.clone(),
            },
            raw_line: None,
            extra_fields: self.extra_fields.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::model::{AssEvent, CLEAN_TEXT_NO_CRLF};
    use crate::time::AssTime;

    #[test]
    fn set_text_str_reuses_capacity_and_clears_raw_line_cache() {
        let mut ev = AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            "0123456789abcdef0123456789abcdef",
        );
        let initial_cap = ev.text.capacity();
        let initial_ptr = ev.text.as_ptr();
        ev.clean_flags = CLEAN_TEXT_NO_CRLF;
        ev.raw_line = Some("Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,old".into());

        // Shorter/equal update fits existing capacity without reallocating and clears caches.
        ev.set_text_str("short");
        assert_eq!(ev.text(), "short");
        assert_eq!(ev.text.capacity(), initial_cap);
        assert_eq!(ev.text.as_ptr(), initial_ptr);
        assert_eq!(ev.clean_flags & CLEAN_TEXT_NO_CRLF, 0);
        assert!(ev.raw_line.is_none());

        // Larger update grows buffer cleanly while preserving None raw_line.
        let long = "x".repeat(initial_cap + 32);
        ev.set_text_str(&long);
        assert_eq!(ev.text(), long);
        assert!(ev.text.capacity() >= long.len());
        assert!(ev.raw_line.is_none());
    }
}
