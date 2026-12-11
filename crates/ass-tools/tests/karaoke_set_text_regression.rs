use ass_tools::karaoke::{parse_karaoke_syllables, rebuild_karaoke_line};

#[test]
fn set_text_with_multibyte_after_inline_tags_does_not_panic_on_rebuild() {
    let mut syls = parse_karaoke_syllables(r"{\k80}ab{\b1}cd");
    assert_eq!(syls.len(), 1);
    syls[0].set_text("漢字");
    let rebuilt = rebuild_karaoke_line(&syls);
    assert_eq!(rebuilt, r"{\k80}漢字");
}

#[test]
fn direct_text_mutation_with_inline_tags_clamps_to_char_boundary() {
    let mut syls = parse_karaoke_syllables(r"{\k80}ab{\b1}cd");
    assert_eq!(syls.len(), 1);
    // Offset 2 is inside the 3-byte UTF-8 char '漢' (bytes 0..3)
    syls[0].text = "漢字".to_owned();
    let rebuilt = rebuild_karaoke_line(&syls);
    assert_eq!(rebuilt, r"{\k80}{\b1}漢字");
}
