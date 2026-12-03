//! `WebVTT` (`.vtt`) parser and serializer for opening/saving second subtitles.
//!
//! Thin re-export wrapper over [`subtitle_formats::vtt`].

pub use subtitle_formats::vtt::{parse_vtt, parse_vtt_bytes, write_vtt};
