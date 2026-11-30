//! Fast-path zero-validation helpers on [`AssEvent`] for hot cross-crate loops
//! (style rename propagation, diagnostics, and style-editor delete checks).

use crate::model::{AssEvent, SmallStr};

#[inline]
fn strip_star_bytes(mut b: &[u8]) -> &[u8] {
    while let Some((&b'*', rest)) = b.split_first() {
        b = rest;
    }
    b
}

impl AssEvent {
    /// Returns the raw UTF-8 bytes of `style` without re-validating UTF-8 on inline `SmallStr`.
    #[inline]
    #[must_use]
    pub fn style_bytes(&self) -> &[u8] {
        match &self.style {
            SmallStr::Inline { len, buf } => &buf[..usize::from(*len)],
            SmallStr::Heap(s) => s.as_bytes(),
        }
    }

    /// Compares this event's `style` (ignoring leading `*`) ASCII case-insensitively against
    /// `target_trimmed` without re-validating inline UTF-8.
    #[inline]
    #[must_use]
    pub fn style_matches_ignore_ascii_case(&self, target_trimmed: &str) -> bool {
        let a = strip_star_bytes(self.style_bytes());
        a.eq_ignore_ascii_case(target_trimmed.as_bytes())
    }

    /// Clones this event with `raw_line` cleared and optional replacement `style` / `text`,
    /// avoiding wasted heap allocations for `raw_line` and replaced `text`/`style` fields.
    #[inline]
    #[must_use]
    pub fn clone_with_edits(&self, new_style: Option<&str>, new_text: Option<String>) -> Self {
        Self {
            stable_id: self.stable_id,
            kind: self.kind,
            clean_flags: if new_style.is_some() || new_text.is_some() {
                0
            } else {
                self.clean_flags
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
        }
    }
}
