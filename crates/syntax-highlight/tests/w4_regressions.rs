//! W4 regression and randomized equivalence tests for `syntax-highlight`.

use syntax_highlight::{
    GridDisplayConfig, IncrementalTokenizer, TagDisplayMode, format_grid_text_into, tokenize,
};

#[test]
fn regression_incremental_clip_drawing_command_and_empty_block_close_brace() {
    // 1. Inserting `}` before `\clip(m 0 0)` must NOT sync on the vector clip's DrawingCommand.
    let mut inc = IncrementalTokenizer::new();
    let line1 = r"{\b1\clip(m 0 0 l 10 10)}Hello";
    inc.set_text(line1);
    let mut edited1 = line1.to_owned();
    edited1.insert(4, '}');
    inc.re_tokenize_edit(&edited1, 4, 4, 5);
    assert_eq!(
        inc.tokens(),
        tokenize(&edited1).as_slice(),
        "incremental mismatch after inserting `}}` before vector \\clip"
    );

    // 2. Overwriting `}` in `{}` must step back to `{` and produce an Error span.
    let line2 = "{}Hello";
    inc.set_text(line2);
    let edited2 = "{aHello";
    inc.re_tokenize_edit(edited2, 1, 2, 2);
    assert_eq!(
        inc.tokens(),
        tokenize(edited2).as_slice(),
        "incremental mismatch after overwriting `}}` in empty block"
    );
}

#[test]
fn incremental_retokenize_matches_full_tokenize_randomized_1000_steps() {
    let mut seed: u64 = 0xD1B5_4A32_D192_ED03;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        #[allow(clippy::cast_possible_truncation)]
        (seed as u32)
    };

    let snippets = [
        "{",
        "}",
        "\\",
        r"\N",
        r"\n",
        r"\h",
        r"\p1",
        r"\p0",
        r"\b1",
        r"\clip(m 0 0 l 5 5)",
        r"\t(0,500,\fs60)",
        "Tiếng Việt ",
        "🎵",
        "a",
        "\r\n",
    ];

    let mut text =
        r"{\an8\clip(m 0 0 l 10 10)}Tiếng Việt\N{\p1}m 0 0{\p0}{\t(0,500,\fs48)}Ok!".to_owned();
    let mut inc = IncrementalTokenizer::new();
    inc.set_text(&text);

    for step in 0..1_000usize {
        // Collect valid UTF-8 char boundaries.
        let mut boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        boundaries.push(text.len());

        let i1 = (next_u32() as usize) % boundaries.len();
        let i2 = (next_u32() as usize) % boundaries.len();
        let (a, b) = if i1 <= i2 {
            (boundaries[i1], boundaries[i2])
        } else {
            (boundaries[i2], boundaries[i1])
        };
        // Keep string size bounded around 0..300 bytes.
        let op = next_u32() % 3;
        let replacement = if text.len() > 260 || op == 0 {
            ""
        } else {
            snippets[(next_u32() as usize) % snippets.len()]
        };

        text.replace_range(a..b, replacement);
        let new_end = a + replacement.len();
        inc.re_tokenize_edit(&text, a, b, new_end);

        let full = tokenize(&text);
        assert_eq!(
            inc.tokens(),
            full.as_slice(),
            "step {step} mismatch on text={text:?} (edit {a}..{b} -> {a}..{new_end})"
        );
    }
}

#[test]
fn grid_display_multibyte_utf8_and_zero_max_chars() {
    let mut out = String::new();
    let raw = r"{\an8}Tiếng Việt 🎵 có dấu";
    format_grid_text_into(
        raw,
        &GridDisplayConfig {
            mode: TagDisplayMode::Hide,
            max_chars: Some(10),
            ..GridDisplayConfig::default()
        },
        &mut out,
    );
    assert_eq!(out, "Tiếng Việt...");

    format_grid_text_into(
        raw,
        &GridDisplayConfig {
            mode: TagDisplayMode::Show,
            max_chars: Some(0),
            ..GridDisplayConfig::default()
        },
        &mut out,
    );
    assert_eq!(out, "");
}
