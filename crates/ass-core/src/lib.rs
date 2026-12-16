//! Core ASS/SSA/SRT subtitle data model, lossless parser/serializer, override-tag parser,
//! charset detection, and command-based undo/redo history.
//!
//! This crate has zero GUI or native FFI dependencies.

#![forbid(unsafe_code)]
#![cfg_attr(not(test), deny(clippy::unwrap_used, clippy::expect_used))]

pub mod charset;
mod event_fast;
pub mod extradata;
pub mod history;
pub mod line_class_meta;
pub mod model;
pub mod parser;
pub mod serializer;
pub mod srt;
pub mod tags;
pub mod time;

use thiserror::Error;

pub use charset::{DetectedEncoding, decode_bytes, decode_bytes_cow};
pub use extradata::{
    EXTRADATA_HEADER, ExtradataEntry, FOLD_DATA_KEY, FoldRange, extract_folds, parse_extradata,
    remapped_folds_for_permutation, remapped_folds_preserving_order,
    wrap_move_command_preserving_folds, wrap_permute_command_preserving_folds, write_folds,
};
pub use history::{
    AttachmentSectionChange, DEFAULT_MAX_HISTORY_BYTES, DEFAULT_MIN_HISTORY_STEPS, EditCommand,
    EventTimeChange, UndoHistory, build_attach_many_command,
};
pub use model::{
    AssEvent, AssStyle, EventEntry, EventKind, EventsSection, KeyValueEntry, KeyValueSection,
    LineEnding, RawSection, ScriptFile, Section, StyleEntry, StylesSection,
};
pub use parser::{parse_ass, parse_ass_bytes};
pub use serializer::{
    serialize_ass, serialize_ass_bytes, serialize_ass_into, serialize_ass_with_sections,
    serialize_ass_with_sections_bytes, serialize_ass_with_sections_into,
};
pub use srt::{parse_srt, parse_srt_bytes, write_srt};
pub use tags::{
    EscapeKind, KaraokeKind, OverrideItem, OverrideTag, RawOverrideItem, TagArgs, TextBlock,
    parse_karaoke_tag, parse_tag_args, parse_text_blocks, scan_override_block,
    serialize_text_blocks,
};
pub use time::AssTime;

/// Errors returned by `ass-core` operations.
#[derive(Debug, Error)]
pub enum AssError {
    #[error("script state is missing for the selected history step")]
    MissingScriptHistoryState,
    #[error("fold metadata changed since this edit was prepared")]
    StaleFoldMetadata,
    #[error("attachment sections changed since this edit was prepared")]
    StaleAttachmentMetadata,
    #[error("event index {0} is out of range")]
    EventIndexOutOfRange(usize),
    #[error("style index {0} is out of range")]
    StyleIndexOutOfRange(usize),
    #[error("invalid event permutation of length {0}")]
    InvalidPermutation(usize),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Non-fatal diagnostic emitted when parsing malformed or unusual subtitle input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseWarning {
    /// 1-based line number where the warning occurred.
    pub line: usize,
    /// Human-readable description of the issue.
    pub message: String,
}

/// Parsed document together with any non-fatal warnings encountered.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseOutcome<T> {
    pub value: T,
    pub warnings: Vec<ParseWarning>,
}
