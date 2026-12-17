//! W5 regression and edge-case tests for `edit-box-ops`.

use edit_box_ops::{
    EditBoxError, TextSelection, effective_state_at, insert_hard_newline, set_alignment, set_color,
    set_font_size, toggle_bold, toggle_italic, toggle_strikeout, toggle_underline,
};

#[test]
fn regression_non_finite_fs_tags_do_not_corrupt_effective_state() {
    for bad in [
        r"{\fs60\fsNaN}Hi",
        r"{\fs60\fsinf}Hi",
        r"{\fs60\fs-inf}Hi",
        r"{\fs60\fs1e500}Hi",
    ] {
        let st = effective_state_at(bad, "Default", &[], bad.len());
        assert!(
            st.font_size.is_finite() && (st.font_size - 60.0).abs() < 1e-6,
            "non-finite \\fs in {bad:?} corrupted font_size to {}",
            st.font_size
        );
    }

    let huge = format!(r"{{\fs60\fs{}}}Hi", "9".repeat(400));
    let st = effective_state_at(&huge, "Default", &[], huge.len());
    assert!(
        st.font_size.is_finite() && (st.font_size - 60.0).abs() < 1e-6,
        "400-digit \\fs corrupted font_size to {}",
        st.font_size
    );
}

#[test]
fn regression_set_alignment_replaces_duplicate_an_across_r_reset() {
    let res = set_alignment(r"{\an2\r\an5}Hello", TextSelection::caret(12), 8).expect("an8");
    assert_eq!(res.text, r"{\an8\r}Hello");
}

#[test]
fn regression_set_font_size_huge_finite_does_not_saturate_i64() {
    let res = set_font_size("Hi", TextSelection::caret(0), 1e20);
    assert!(!res.text.contains("9223372036854775807"));
    assert!(res.text.starts_with(r"{\fs100000000000000000000}"));
}

#[test]
fn equivalence_set_color_and_ops_edge_cases() {
    // Error paths.
    assert_eq!(
        set_color("Hi", TextSelection::caret(0), 0, 0, 255, 0),
        Err(EditBoxError::InvalidColorChannel(0))
    );
    assert_eq!(
        set_color("Hi", TextSelection::caret(0), 5, 0, 255, 0),
        Err(EditBoxError::InvalidColorChannel(5))
    );
    assert_eq!(
        set_alignment("Hi", TextSelection::caret(0), 0),
        Err(EditBoxError::InvalidAlignment(0))
    );
    assert_eq!(
        set_alignment("Hi", TextSelection::caret(0), 10),
        Err(EditBoxError::InvalidAlignment(10))
    );

    // Empty input.
    let empty_c = set_color("", TextSelection::caret(0), 1, 255, 255, 0).expect("empty");
    assert_eq!(empty_c.text, r"{\1c&H00FFFF&}");
    let empty_nl = insert_hard_newline("", TextSelection::caret(0));
    assert_eq!(empty_nl.text, r"\N");

    // Unicode / multi-byte UTF-8 (Vietnamese + emoji) with caret and range selection.
    let uni = r"{\1c&HFFFFFF&}Tiếng Việt 🎵";
    let start = uni.find("Việt").expect("Việt");
    let end = start + "Việt".len();
    let res = set_color(uni, TextSelection::caret(start), 1, 0, 255, 0).expect("uni caret");
    assert!(res.text.is_char_boundary(res.selection.start));
    assert!(res.text.contains(r"\1c&H00FF00&"));
    let bold = toggle_bold(uni, TextSelection { start, end }, "Default", &[]);
    assert!(bold.text.contains(r"{\b1}Việt{\b0}"));

    // Unclosed `{`, stray `}` without `{`, and adjacent override blocks.
    let unclosed = "Hello {unclosed";
    let r_unclosed = set_color(
        unclosed,
        TextSelection::caret(unclosed.len()),
        1,
        0x33,
        0x22,
        0x11,
    )
    .expect("unclosed");
    assert!(r_unclosed.text.contains(r"\1c&H112233&"));

    let stray = "Hello }world";
    let r_stray = set_color(
        stray,
        TextSelection::caret(stray.len()),
        1,
        0x33,
        0x22,
        0x11,
    )
    .expect("stray");
    assert!(r_stray.text.ends_with(r"{\1c&H112233&}"));

    let adj = r"{\b1}{\c&H0000FF&}Hi";
    let r_adj = set_color(
        adj,
        TextSelection::caret(adj.find("Hi").expect("Hi")),
        1,
        0,
        255,
        0,
    )
    .expect("adj");
    assert_eq!(r_adj.text, r"{\b1}{\1c&H00FF00&}Hi");

    // Huge 20,000-char input.
    let unit = r"{\pos(960,540)\t(0,250,\fscx120\fscy120\blur2)\c&H00FFFF&}Typeset ";
    let huge = unit.repeat(300);
    let mid = huge[10_000..].find("Typeset").expect("Typeset") + 10_000;
    let r_huge = set_color(&huge, TextSelection::caret(mid), 1, 0x56, 0x34, 0x12).expect("huge");
    assert!(r_huge.text.contains(r"\1c&H123456&"));
    assert_eq!(
        effective_state_at(&r_huge.text, "Default", &[], r_huge.selection.start).primary_color,
        "&H123456&"
    );
}

#[test]
fn w14_selection_offsets_paren_tags_t_recursion_and_case3_adjacent_block() {
    // 1) Unbalanced `(` in non-`\t` tag (`\fnFont(`) ends at next `\`.
    let paren_line = r"{\fnFont(Name\b1}Hello";
    assert!(effective_state_at(paren_line, "Default", &[], paren_line.len()).bold);

    // 2) `toggle_bold` recurses into `\t(...)` so toggle off adds `\b0` and second press removes `\b0`.
    let t_line = r"{\t(0,500,\b1)}Hello";
    let t_hello = t_line.find("Hello").expect("Hello");
    let t1 = toggle_bold(t_line, TextSelection::caret(t_hello), "Default", &[]);
    assert_eq!(t1.text, r"{\t(0,500,\b1)\b0}Hello");
    let t2 = toggle_bold(&t1.text, t1.selection, "Default", &[]);
    assert_eq!(t2.text, t_line);

    // 3) Shrinking `start_edit` AND shrinking `end_edit` track non-empty selection boundaries cleanly.
    let shrink_line = r"Hi {\b1\an8}Hello{\b0\an5} world";
    // Selection spans from inside start block (index 5 = `\b1|`) to after end block (index 26 = `\an5}|`).
    let s1 = toggle_bold(
        shrink_line,
        TextSelection { start: 5, end: 26 },
        "Default",
        &[],
    );
    assert_eq!(s1.text, r"Hi {\an8}Hello{\an5} world");
    assert_eq!(s1.selection, TextSelection { start: 9, end: 20 });

    // 4) `set_alignment` adjusts non-empty selection safely on shrinking duplicate block.
    let an_shrink = r"{\an12\an34}Hello";
    let al = set_alignment(an_shrink, TextSelection { start: 3, end: 17 }, 8).expect("an8");
    assert_eq!(al.text, r"{\an8}Hello");
    assert_eq!(al.selection, TextSelection { start: 5, end: 11 });

    // 5) Caret before `{\b1}` after an earlier block merges into `{\b1}` (Case 3) instead of inserting duplicate `{}`.
    let adj = r"{\an8}Hello {\b1}world";
    let b_idx = adj.find(r"{\b1}").expect("b1");
    let adj_res = toggle_bold(adj, TextSelection::caret(b_idx), "Default", &[]);
    assert_eq!(adj_res.text, r"{\an8}Hello world");
}

#[test]
fn w24_n1_sequential_bold_italic_underline_strikeout_preserves_text_and_tags() {
    let r1 = toggle_bold(
        "First gap line",
        TextSelection { start: 0, end: 14 },
        "Default",
        &[],
    );
    assert_eq!(r1.text, r"{\b1}First gap line{\b0}");
    assert_eq!(
        &r1.text[r1.selection.start..r1.selection.end],
        "First gap line"
    );

    let r2 = toggle_italic(&r1.text, r1.selection, "Default", &[]);
    assert_eq!(r2.text, r"{\b1\i1}First gap line{\b0\i0}");
    assert_eq!(
        &r2.text[r2.selection.start..r2.selection.end],
        "First gap line"
    );

    let r3 = toggle_underline(&r2.text, r2.selection, "Default", &[]);
    assert_eq!(r3.text, r"{\b1\i1\u1}First gap line{\b0\i0\u0}");
    assert_eq!(
        &r3.text[r3.selection.start..r3.selection.end],
        "First gap line"
    );

    let r4 = toggle_strikeout(&r3.text, r3.selection, "Default", &[]);
    assert_eq!(r4.text, r"{\b1\i1\u1\s1}First gap line{\b0\i0\u0\s0}");
    assert_eq!(
        &r4.text[r4.selection.start..r4.selection.end],
        "First gap line"
    );

    // Extradata + Vietnamese UTF-8 full sequence.
    let uni = "{=1}Tiếng Việt";
    let u0 = uni.find("Tiếng").expect("Tiếng");
    let u1 = toggle_bold(
        uni,
        TextSelection {
            start: u0,
            end: uni.len(),
        },
        "Default",
        &[],
    );
    let u2 = toggle_italic(&u1.text, u1.selection, "Default", &[]);
    let u3 = toggle_underline(&u2.text, u2.selection, "Default", &[]);
    assert_eq!(u3.text, r"{=1}{\b1\i1\u1}Tiếng Việt{\b0\i0\u0}");
    assert_eq!(&u3.text[u3.selection.start..u3.selection.end], "Tiếng Việt");
}
