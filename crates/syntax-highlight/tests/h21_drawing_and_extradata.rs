use syntax_highlight::{
    GridDisplayConfig, TagDisplayMode, TokenKind, format_grid_text_into, tokenize_into,
};

#[test]
fn h21_syntax_highlight_drawing_plus_reset_and_extradata_overflow() {
    let mut spans = Vec::new();

    // 1. {\p+1} must enter drawing mode.
    let plus_line = r"{\p+1}m 0 0 l 10 10";
    tokenize_into(plus_line, &mut spans);
    assert!(
        spans.iter().any(|s| s.kind == TokenKind::DrawingCommand
            && &plus_line[s.start..s.end] == "m 0 0 l 10 10"),
        "expected DrawingCommand after \\p+1, got: {spans:?}"
    );

    // 2. {\r} and {\rStyle} must exit drawing mode so following text is PlainText.
    for reset_line in [
        r"{\p1}m 0 0 l 10 10{\r}Hello",
        r"{\p1}m 0 0 l 10 10{\rDefault}Hello",
    ] {
        tokenize_into(reset_line, &mut spans);
        assert!(
            spans
                .iter()
                .any(|s| s.kind == TokenKind::PlainText && &reset_line[s.start..s.end] == "Hello"),
            "expected PlainText for 'Hello' after \\r in {reset_line:?}, got: {spans:?}"
        );
    }

    // 3. {\rnd10} / {\rndx5} is NOT \r and must stay in drawing mode.
    for rnd_line in [r"{\p1}m 0 0{\rnd10}l 10 10", r"{\p1}m 0 0{\rndx5}l 10 10"] {
        tokenize_into(rnd_line, &mut spans);
        assert!(
            spans
                .iter()
                .any(|s| s.kind == TokenKind::DrawingCommand
                    && &rnd_line[s.start..s.end] == "l 10 10"),
            "expected DrawingCommand to remain active after \\rnd* in {rnd_line:?}, got: {spans:?}"
        );
    }

    // 4. u32-overflowing extradata prefix must NOT be stripped as extradata.
    let overflow_line = "{=4294967296}Hello";
    let mut out = String::new();
    let cfg = GridDisplayConfig {
        mode: TagDisplayMode::Show,
        ..GridDisplayConfig::default()
    };
    format_grid_text_into(overflow_line, &cfg, &mut out);
    assert_eq!(
        out, overflow_line,
        "u32-overflowing {{=4294967296}} must not be stripped as extradata"
    );
}
