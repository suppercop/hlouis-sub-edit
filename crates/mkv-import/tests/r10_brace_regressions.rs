use ass_core::tags::{EscapeKind, OverrideItem, TextBlock, parse_text_blocks};
use mkv_import::srt_text_to_ass_into;

fn ass_visible_text(ass: &str) -> String {
    let mut vis = String::new();
    for block in parse_text_blocks(ass) {
        match block {
            TextBlock::Plain(s) => vis.push_str(&s),
            TextBlock::Escape(EscapeKind::HardNewline | EscapeKind::SoftNewline) => vis.push('\n'),
            TextBlock::Escape(EscapeKind::HardSpace) => vis.push(' '),
            TextBlock::Override {
                items,
                closed: false,
            } => {
                vis.push('{');
                for item in items {
                    match item {
                        OverrideItem::Comment(c) => vis.push_str(&c),
                        OverrideItem::Tag(t) if t.name == "N" && t.raw_args.is_empty() => {
                            vis.push('\n');
                        }
                        OverrideItem::Tag(t) => {
                            vis.push('\\');
                            vis.push_str(&t.name);
                            vis.push_str(&t.raw_args);
                        }
                    }
                }
            }
            TextBlock::Override { closed: true, .. } | TextBlock::Drawing { .. } => {}
        }
    }
    vis
}

#[test]
fn r10_unclosed_or_literal_brace_never_hides_text() {
    let mut out = String::new();

    // Plain literal `{` with no following `}` in final ASS text must remain ASCII `{`.
    srt_text_to_ass_into("Set {x", &mut out);
    assert_eq!(out, "Set {x");

    srt_text_to_ass_into("<i>world</i> {x", &mut out);
    assert_eq!(out, r"{\i1}world{\i0} {x");

    for input in [
        "{Hello <i>world</i>",
        "{Hello {b}world{/b}",
        r#"{Hello <font color="red">world</font>"#,
        "{Hello } world",
        "{Hello",
        r"{\an8_broken <i>world</i>",
    ] {
        srt_text_to_ass_into(input, &mut out);
        let vis = ass_visible_text(&out);
        assert!(
            vis.contains("Hello") || vis.contains("an8_broken"),
            "text disappeared for {input:?} -> ass={out:?} -> vis={vis:?}"
        );
    }

    // Long input with thousands of `{` stays O(n) and accurate.
    let mut long_in = "{".repeat(5_000);
    long_in.push_str("<i>end</i> {tail");
    srt_text_to_ass_into(&long_in, &mut out);
    assert_eq!(out.matches('\u{FF5B}').count(), 5_000);
    assert!(out.ends_with(r"{\i1}end{\i0} {tail"));

    // Legacy brace tags and {\an8} must remain unchanged.
    srt_text_to_ass_into(r"{\an8}Hello {b}world{/b}", &mut out);
    assert_eq!(out, r"{\an8}Hello {\b1}world{\b0}");
}

#[test]
fn r10_seeded_fuzz_visible_text_preserved() {
    let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut next_u32 = || -> u32 {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 32) as u32
    };

    let tokens = [
        ("alpha", "alpha"),
        ("beta", "beta"),
        (" ", " "),
        ("{", "{"),
        ("}", "}"),
        ("<i>", ""),
        ("</i>", ""),
        ("{b}", ""),
        ("{/b}", ""),
        (r#"<font color="red">"#, ""),
        ("</font>", ""),
        (r"{\an8}", ""),
        ("&amp;", "&"),
        ("\n", "\n"),
    ];

    let mut input = String::new();
    let mut expected_vis = String::new();
    let mut out = String::new();

    for case in 0..300 {
        input.clear();
        expected_vis.clear();
        let count = 3 + (next_u32() % 12) as usize;
        for _ in 0..count {
            let idx = (next_u32() as usize) % tokens.len();
            let (raw, vis) = tokens[idx];
            input.push_str(raw);
            expected_vis.push_str(vis);
        }
        srt_text_to_ass_into(&input, &mut out);
        let raw_vis = ass_visible_text(&out);
        let last_close = out.rfind('}');
        if let Some(close_pos) = last_close {
            assert!(
                !out[close_pos..].contains('\u{FF5B}'),
                "case {case}: U+FF5B appeared after last `}}`: out={out:?}"
            );
            assert_eq!(
                raw_vis.replace('\u{FF5B}', "{"),
                expected_vis,
                "case {case}: input={input:?}, ass={out:?}"
            );
        } else {
            assert!(
                !out.contains('\u{FF5B}'),
                "case {case}: U+FF5B appeared with no `}}` in output: out={out:?}"
            );
            assert_eq!(
                raw_vis, expected_vis,
                "case {case}: input={input:?}, ass={out:?}"
            );
        }
    }
}
