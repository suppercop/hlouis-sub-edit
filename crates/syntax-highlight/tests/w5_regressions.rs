//! W5 regression and equivalence tests for `syntax-highlight`.

use syntax_highlight::{
    GridDisplayConfig, IncrementalTokenizer, TagDisplayMode, TokenKind, format_grid_text_into,
    tokenize,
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
    let huge = format!(
        "{}{}",
        r"{\pos(10,20)}Hello Tiếng Việt 🎵 ".repeat(400),
        "{unclosed"
    );
    let cases = [
        r"{\an8}Hello{\i1} world{\i0}!",
        r"{\an8}Tiếng Việt 🎵 có dấu{\b1} đẹp",
        r"Hello{\an8}",
        r"a{b{c",
        r"stray}brace}only",
        "",
        huge.as_str(),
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
            let sample_limits: Vec<usize> = if full_chars.len() > 64 {
                vec![
                    0,
                    1,
                    5,
                    16,
                    63,
                    256,
                    full_chars.len() - 1,
                    full_chars.len(),
                    full_chars.len() + 2,
                ]
            } else {
                (0..=full_chars.len() + 2).collect()
            };
            for max_c in sample_limits {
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
                    "mismatch for mode={mode:?}, max_chars={max_c}"
                );
            }
        }
    }
}

fn assert_incremental_edit_matches_full(
    base: &str,
    edit_start: usize,
    old_end: usize,
    replacement: &str,
) {
    let mut inc = IncrementalTokenizer::new();
    inc.set_text(base);
    assert_eq!(inc.tokens(), tokenize(base).as_slice());

    let mut edited = String::with_capacity(base.len() + replacement.len());
    edited.push_str(&base[..edit_start]);
    edited.push_str(replacement);
    edited.push_str(&base[old_end..]);

    inc.re_tokenize_edit(&edited, edit_start, old_end, edit_start + replacement.len());
    assert_eq!(
        inc.tokens(),
        tokenize(&edited).as_slice(),
        "incremental mismatch on base={base:?} edit={edit_start}..{old_end} repl={replacement:?}"
    );
}

#[test]
fn equivalence_re_tokenize_edit_matches_full_tokenize_all_edge_cases() {
    // Empty and single-char inputs.
    assert_incremental_edit_matches_full("", 0, 0, "a");
    assert_incremental_edit_matches_full("a", 0, 1, "");
    assert_incremental_edit_matches_full("a", 0, 1, "b");

    // Unicode / multi-byte UTF-8 (Vietnamese, CJK, 4-byte emoji) inside PlainText and near braces.
    let uni = r"{\b1}Tiếng Việt 🎵 日本語{\b0} cuối";
    let vn_pos = uni.find("Việt").expect("Việt");
    assert_incremental_edit_matches_full(uni, vn_pos, vn_pos, "đẹp ");
    assert_incremental_edit_matches_full(uni, vn_pos, vn_pos + "Việt".len(), "Nam");
    let emoji_pos = uni.find('🎵').expect("emoji");
    assert_incremental_edit_matches_full(uni, emoji_pos, emoji_pos + '🎵'.len_utf8(), "🎶");

    // Unclosed `{`, stray `}` without `{`, nested `{`.
    assert_incremental_edit_matches_full("Hello {unclosed", 2, 2, "X");
    assert_incremental_edit_matches_full("Hello }stray", 2, 2, "X");
    assert_incremental_edit_matches_full("Hello }stray", 6, 7, "");
    assert_incremental_edit_matches_full(r"{\b1{nested}Hello", 13, 13, "!");
    assert_incremental_edit_matches_full(r"{\b1}Hello{\i1}World", 7, 7, "{");
    assert_incremental_edit_matches_full(r"{\b1}Hello{\i1}World", 7, 7, "}");
    assert_incremental_edit_matches_full(r"{\b1}Hello{\i1}World", 7, 7, r"\");

    // Creating `\N`/`\n`/`\h` via insertion OR deletion of an intervening char (`a\xN` -> `a\N`).
    assert_incremental_edit_matches_full(r"a\xN", 2, 3, "");
    assert_incremental_edit_matches_full(r"a\xn", 2, 3, "");
    assert_incremental_edit_matches_full(r"a\xh", 2, 3, "");
    assert_incremental_edit_matches_full(r"a\x", 2, 3, "N");
    assert_incremental_edit_matches_full(r"a\", 2, 2, "N");

    // Deleting an entire PlainText token to empty between two override blocks.
    assert_incremental_edit_matches_full(r"{\b1}Hi{\b0}", 5, 7, "");

    // Heavy 2000-char ui-editbox line + huge 20,000-char line.
    let unit = r"{\pos(960,540)\t(0,250,\fscx120\fscy120\blur2)\c&H00FFFF&}Typeset ";
    let mut heavy = String::with_capacity(2_200);
    let mut reps = 0usize;
    while heavy.len() < 2_000 {
        heavy.push_str(unit);
        reps += 1;
    }
    assert_eq!(tokenize(&heavy).len(), reps * 16);
    let mid = heavy[1_000..].find("Typeset").expect("Typeset") + 1_000;
    assert_incremental_edit_matches_full(&heavy, mid, mid, "x");
    assert_incremental_edit_matches_full(&heavy, mid, mid + 1, "");

    let huge = unit.repeat(300);
    let huge_mid = huge[10_000..].find("Typeset").expect("Typeset") + 10_000;
    assert_incremental_edit_matches_full(&huge, huge_mid, huge_mid, "日本語");
}
