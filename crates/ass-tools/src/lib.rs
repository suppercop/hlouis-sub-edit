//! Pure-logic subtitle editing tools matching Aegisub 3.5.1 semantics.
//!
//! All mutating tools return `ass_core::EditCommand` batches so every operation is undoable
//! as a single atomic step through `ass_core::UndoHistory`.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod find_replace;
pub mod join_split;
pub mod karaoke;
pub mod resample;
pub mod select;
pub mod shift;
pub mod tpp;

use thiserror::Error;

pub use find_replace::{FindReplaceOptions, SearchField, SearchScope, find_and_replace};
pub use join_split::{JoinMode, SplitMode, join_lines, split_line};
pub use karaoke::{
    KaraokeSyllable, merge_syllables, parse_karaoke_syllables, rebuild_karaoke_line,
    set_syllable_duration, split_syllable,
};
pub use resample::{AspectRatioMode, ResampleOptions, resample_resolution};
pub use select::{MatchMode, SelectField, SelectLinesOptions, SelectionAction, select_lines};
pub use shift::{ShiftAffect, ShiftAmount, ShiftDirection, ShiftOptions, ShiftTarget, shift_times};
pub use tpp::{AdjacentLinkConfig, KeyframeSnapConfig, TppOptions, timing_post_process};

/// Errors returned by `ass-tools` operations.
#[derive(Debug, Error)]
pub enum ToolsError {
    #[error("invalid regular expression: {0}")]
    InvalidRegex(#[from] regex::Error),
    #[error("invalid event index: {0}")]
    InvalidEventIndex(usize),
    #[error("operation requires at least two selected lines")]
    InsufficientLines,
    #[error("frame-time table cannot be empty when shifting by frames")]
    EmptyFrameTable,
    #[error("invalid target resolution {0}x{1} (must be > 0)")]
    InvalidResolution(u32, u32),
    #[error(
        "the script's {key} is `{value}`, which is not a positive integer; set it or pass an explicit source resolution"
    )]
    InvalidSourceResolution { key: &'static str, value: String },
}
