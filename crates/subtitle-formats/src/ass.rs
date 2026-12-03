//! Native Advanced `SubStation` Alpha (`.ass`) reader and writer.
//!
//! Delegates directly to `ass-core` so clean ASS files preserve byte-identical round-trips.

use crate::SubtitleFormatError;
use ass_core::{ScriptFile, parse_ass, serialize_ass};

/// Parses an ASS script from UTF-8 text, returning the [`ScriptFile`] and any non-fatal warnings.
pub fn open_ass(text: &str) -> Result<(ScriptFile, Vec<String>), SubtitleFormatError> {
    if text.is_empty() {
        return Err(SubtitleFormatError::EmptyInput);
    }
    let outcome = parse_ass(text);
    let warnings = outcome
        .warnings
        .into_iter()
        .map(|w| format!("line {}: {}", w.line, w.message))
        .collect();
    Ok((outcome.value, warnings))
}

/// Serializes a [`ScriptFile`] to ASS text (byte-identical for unmodified clean ASS).
#[must_use]
pub fn write_ass(script: &ScriptFile) -> String {
    serialize_ass(script)
}
