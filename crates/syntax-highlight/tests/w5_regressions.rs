//! W5 regression and equivalence tests for `syntax-highlight`.

use syntax_highlight::{
    GridDisplayConfig, TagDisplayMode, TokenKind, format_grid_text_into, tokenize,
};

#[test]
fn regression_vector_clip_line_and_spline_commands_highlighted() {
    let line = r"{\clip(l 0 0 10 10)}Hi{\iclip(2,s 0 0 10 10 20 0)}Yo";
    let toks = tokenize(line);
    assert!(
        toks.iter()
            .any(|t| t.kind == TokenKind::DrawingCommand && &line[t.start..t.end] == "l 0 0 10 10")
    );
    assert!(toks.iter().any(|t| {
        t.kind == TokenKind::DrawingCommand && &line[t.start..t.end] == "s 0 0 10 10 20 0"
    }));
}

#[test]
fn equivalence_grid_display_truncated_matches_untruncated_prefix() {
    let cases = [
        r"{\an8}Hello{\i1} world{\i0}!",
        r"{\an8}Tiếng Việt 🎵 có dấu{\b1} đẹp",
        r"Hello{\an8}",
        r"a{b{c",
        "",
    ];
    let mut full = String::new();
    let mut trunc = String::new();
    for raw in cases {
        for mode in [
            TagDisplayMode::Show,
            TagDisplayMode::Simplify,
            TagDisplayMode::Hide,
        ] {
            format_grid_text_into(
                raw,
                &GridDisplayConfig {
                    mode,
                    max_chars: None,
                    ..GridDisplayConfig::default()
                },
                &mut full,
            );
            let full_chars: Vec<char> = full.chars().collect();
            for max_c in 0..=full_chars.len() + 2 {
                format_grid_text_into(
                    raw,
                    &GridDisplayConfig {
                        mode,
                        max_chars: Some(max_c),
                        ..GridDisplayConfig::default()
                    },
                    &mut trunc,
                );
                let expected = if max_c == 0 {
                    String::new()
                } else if full_chars.len() <= max_c {
                    full.clone()
                } else {
                    let mut s: String = full_chars[..max_c].iter().collect();
                    s.push_str("...");
                    s
                };
                assert_eq!(
                    trunc, expected,
                    "mismatch for raw={raw:?}, mode={mode:?}, max_chars={max_c}"
                );
            }
        }
    }
}
