use mkv_subs::SubtitleCodec;
use mkv_subs::ebml::{id as ebml_id, is_segment_top_level_id};

#[test]
fn legacy_codecs_and_chained_segment_boundaries_are_recognized() {
    assert_eq!(SubtitleCodec::from_codec_id("S_ASS"), SubtitleCodec::Ass);
    assert_eq!(SubtitleCodec::from_codec_id("S_SSA"), SubtitleCodec::Ssa);
    assert_eq!(
        SubtitleCodec::from_codec_id("S_TEXT/ASCII"),
        SubtitleCodec::Srt
    );
    assert_eq!(
        SubtitleCodec::from_codec_id("D_WEBVTT/SUBTITLES"),
        SubtitleCodec::WebVtt
    );
    assert!(is_segment_top_level_id(ebml_id::EBML));
    assert!(is_segment_top_level_id(ebml_id::SEGMENT));
}
