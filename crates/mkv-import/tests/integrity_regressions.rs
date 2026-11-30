use mkv_import::srt_text_to_ass_into;

#[test]
fn srt_tag_converter_does_not_panic_on_non_ascii_tags_or_hex_and_preserves_fontana() {
    let mut out = String::new();
    srt_text_to_ass_into("<日本語>", &mut out);
    assert_eq!(out, "<日本語>");

    srt_text_to_ass_into("<font color=\"#日本\">x</font>", &mut out);
    assert_eq!(out, r"x{\r}");

    srt_text_to_ass_into("<fontana>hello", &mut out);
    assert_eq!(out, "<fontana>hello");
}
