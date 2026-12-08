//! Exhaustive W5 equivalence tests proving `hlouis-tools` SWAR fast paths produce the exact same
//! output as an independent scalar reference implementation across all byte-mask, chunk-boundary,
//! UTF-8 multibyte, Unicode whitespace, override-tag, `\N`/`\n`/`\h`, CRLF, and drawing cases.

use hlouis_tools::{CleanOptions, clean_line_into};

#[derive(Clone, Debug)]
enum Tok<'a> {
    Tag(&'a str),
    Drawing(&'a str),
    Newline(&'a str),
    HardSpace,
    Space(&'a str),
    Text(&'a str),
}

fn is_cleanable_space_char(c: char) -> bool {
    matches!(
        c,
        ' ' | '\t' | '\u{00A0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200B}' | '\u{202F}' | '\u{205F}' | '\u{2060}' | '\u{3000}' | '\u{FEFF}'
    )
}

fn parse_drawing_scale(block: &str, drawing_scale: &mut u32) {
    let start = usize::from(block.starts_with('{'));
    let _ = ass_core::scan_override_block(block, start, |item| {
        if let ass_core::RawOverrideItem::Tag {
            name: "p",
            raw_args,
        } = item
        {
            let t = raw_args.trim();
            if t.is_empty() {
                *drawing_scale = 0;
                return;
            }
            if let Some(rest) = t.strip_prefix('-') {
                if rest.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
                    *drawing_scale = 0;
                }
                return;
            }
            let digits = t.strip_prefix('+').unwrap_or(t);
            let mut val = 0u32;
            let mut any = false;
            for b in digits.bytes() {
                if b.is_ascii_digit() {
                    any = true;
                    val = val.saturating_mul(10).saturating_add(u32::from(b - b'0'));
                } else {
                    break;
                }
            }
            if any {
                *drawing_scale = val;
            }
        }
    });
}

fn tokenize_scalar(input: &str) -> Vec<Tok<'_>> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut drawing_scale = 0u32;
    let mut toks: Vec<Tok<'_>> = Vec::new();

    while i < len {
        if bytes[i] == b'{' {
            let start = i;
            i += 1;
            while i < len && bytes[i] != b'}' {
                i += 1;
            }
            if i < len {
                i += 1;
            }
            let block = &input[start..i];
            parse_drawing_scale(block, &mut drawing_scale);
            toks.push(Tok::Tag(block));
            continue;
        }
        if drawing_scale > 0 {
            let start = i;
            while i < len && bytes[i] != b'{' {
                i += 1;
            }
            toks.push(Tok::Drawing(&input[start..i]));
            continue;
        }
        if bytes[i] == b'\\' && i + 1 < len {
            match bytes[i + 1] {
                b'N' | b'n' => {
                    toks.push(Tok::Newline(&input[i..i + 2]));
                    i += 2;
                    continue;
                }
                b'h' => {
                    toks.push(Tok::HardSpace);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        let ch = input[i..].chars().next().expect("char");
        if is_cleanable_space_char(ch) {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                let c2 = input[i..].chars().next().expect("char");
                if is_cleanable_space_char(c2) {
                    i += c2.len_utf8();
                } else {
                    break;
                }
            }
            toks.push(Tok::Space(&input[start..i]));
        } else {
            let start = i;
            i += ch.len_utf8();
            while i < len {
                if bytes[i] == b'{'
                    || (bytes[i] == b'\\'
                        && i + 1 < len
                        && matches!(bytes[i + 1], b'N' | b'n' | b'h'))
                {
                    break;
                }
                let c2 = input[i..].chars().next().expect("char");
                if is_cleanable_space_char(c2) {
                    break;
                }
                i += c2.len_utf8();
            }
            toks.push(Tok::Text(&input[start..i]));
        }
    }
    toks
}

fn map_fullwidth_ascii_punct_scalar(c: char) -> Option<char> {
    let cp = c as u32;
    if (0xFF01..=0xFF5E).contains(&cp)
        && let Some(ascii) = char::from_u32(cp - 0xFEE0)
        && !ascii.is_ascii_alphanumeric()
        && !matches!(ascii, '\\' | '{' | '}')
    {
        return Some(ascii);
    }
    None
}

fn push_punct_scalar(c: char, fix_ellipsis: bool, out: &mut String) {
    if let Some(ascii) = map_fullwidth_ascii_punct_scalar(c) {
        out.push(ascii);
        return;
    }
    match c {
        '\u{3001}' => out.push(','),
        '\u{3002}' => out.push('.'),
        '\u{301C}' => out.push('~'),
        '\u{203C}' => out.push_str("!!"),
        '\u{2047}' => out.push_str("??"),
        '\u{2048}' => out.push_str("?!"),
        '\u{2049}' => out.push_str("!?"),
        '\u{2025}' => out.push_str(if fix_ellipsis { "..." } else { ".." }),
        '\u{2026}' | '\u{22EF}' => out.push_str("..."),
        _ => out.push(c),
    }
}

fn clean_text_scalar(s: &str, opts: CleanOptions, out: &mut String) {
    if !opts.fix_ellipsis && !opts.normalize_fullwidth_punctuation {
        out.push_str(s);
        return;
    }
    let mut dot_count = 0usize;
    let mut has_precomposed = false;
    let flush = |dot_count: &mut usize, has_precomposed: &mut bool, out: &mut String| {
        if *dot_count == 0 && !*has_precomposed {
            return;
        }
        if *has_precomposed || *dot_count >= 2 {
            out.push_str("...");
        } else {
            out.push('.');
        }
        *dot_count = 0;
        *has_precomposed = false;
    };
    for c in s.chars() {
        if opts.fix_ellipsis {
            if c == '.'
                || (opts.normalize_fullwidth_punctuation && matches!(c, '\u{FF0E}' | '\u{3002}'))
            {
                dot_count += 1;
                continue;
            }
            if matches!(c, '\u{2025}' | '\u{2026}' | '\u{22EF}') {
                has_precomposed = true;
                continue;
            }
        }
        flush(&mut dot_count, &mut has_precomposed, out);
        if opts.normalize_fullwidth_punctuation {
            push_punct_scalar(c, opts.fix_ellipsis, out);
        } else {
            out.push(c);
        }
    }
    flush(&mut dot_count, &mut has_precomposed, out);
}

/// Completely independent, zero-SWAR scalar reference implementation of the whitespace cleaner.
fn reference_clean_scalar(input: &str, opts: CleanOptions) -> String {
    let toks = tokenize_scalar(input);
    let first_content = toks
        .iter()
        .position(|t| matches!(t, Tok::Drawing(_) | Tok::HardSpace | Tok::Text(_)));
    let Some(first_c) = first_content else {
        let mut out = String::new();
        for t in toks {
            if let Tok::Tag(s) = t {
                out.push_str(s);
            }
        }
        return out;
    };
    let last_content = toks
        .iter()
        .rposition(|t| matches!(t, Tok::Drawing(_) | Tok::HardSpace | Tok::Text(_)))
        .expect("has content");

    let mut out = String::new();
    for t in &toks[..first_c] {
        if let Tok::Tag(s) = t {
            out.push_str(s);
        }
    }

    let mut idx = first_c;
    let mut prev_was_drawing = false;
    let mut after_newline = false;
    while idx <= last_content {
        match toks[idx] {
            Tok::Drawing(s) => {
                out.push_str(s);
                prev_was_drawing = true;
                after_newline = false;
                idx += 1;
            }
            Tok::HardSpace => {
                out.push_str(r"\h");
                prev_was_drawing = false;
                after_newline = false;
                idx += 1;
            }
            Tok::Text(s) => {
                clean_text_scalar(s, opts, &mut out);
                prev_was_drawing = false;
                after_newline = false;
                idx += 1;
            }
            Tok::Tag(s) => {
                out.push_str(s);
                idx += 1;
            }
            Tok::Space(s) => {
                let mut look = idx + 1;
                while look <= last_content && matches!(toks[look], Tok::Tag(_) | Tok::Space(_)) {
                    look += 1;
                }
                let followed_by_nl = look <= last_content && matches!(toks[look], Tok::Newline(_));
                if !prev_was_drawing && !after_newline && !followed_by_nl {
                    if opts.collapse_internal_spaces && (s.len() > 1 || s != " ") {
                        out.push(' ');
                    } else {
                        out.push_str(s);
                    }
                }
                idx += 1;
            }
            Tok::Newline(nl) => {
                prev_was_drawing = false;
                after_newline = true;
                if opts.collapse_repeated_newlines {
                    let mut count = 1u32;
                    let mut next = idx + 1;
                    while next <= last_content {
                        match toks[next] {
                            Tok::Space(_) => next += 1,
                            Tok::Newline(_) => {
                                count += 1;
                                next += 1;
                            }
                            _ => break,
                        }
                    }
                    out.push_str(if count == 1 { nl } else { r"\N" });
                    idx = next;
                } else {
                    out.push_str(nl);
                    idx += 1;
                }
            }
        }
    }

    for t in &toks[last_content + 1..] {
        if let Tok::Tag(s) = t {
            out.push_str(s);
        }
    }
    out
}

fn assert_matches_reference(input: &str, opts: CleanOptions) {
    let mut out = String::new();
    let changed = clean_line_into(input, opts, &mut out);
    let actual = if changed { out } else { input.to_owned() };
    let expected = reference_clean_scalar(input, opts);
    assert_eq!(
        actual, expected,
        "SWAR cleaner diverged from scalar reference\n  input:    {input:?}\n  opts:     {opts:?}\n  changed:  {changed}"
    );
    assert_eq!(
        changed,
        expected != input,
        "changed flag diverged for input={input:?} opts={opts:?}"
    );
}

fn all_clean_options() -> [CleanOptions; 16] {
    let mut out = [CleanOptions::default(); 16];
    let mut idx = 0usize;
    for collapse_repeated_newlines in [false, true] {
        for collapse_internal_spaces in [false, true] {
            for fix_ellipsis in [false, true] {
                for normalize_fullwidth_punctuation in [false, true] {
                    out[idx] = CleanOptions {
                        selected_only: false,
                        include_comments: false,
                        collapse_repeated_newlines,
                        collapse_internal_spaces,
                        fix_ellipsis,
                        normalize_fullwidth_punctuation,
                    };
                    idx += 1;
                }
            }
        }
    }
    out
}

#[test]
fn swar_equivalence_across_chunk_alignments_and_unicode() {
    let all_opts = all_clean_options();
    let cleanable_spaces = [
        " ", "\t", "\u{00A0}", "\u{1680}", "\u{2000}", "\u{2001}", "\u{2002}", "\u{2003}",
        "\u{2004}", "\u{2005}", "\u{2006}", "\u{2007}", "\u{2008}", "\u{2009}", "\u{200A}",
        "\u{200B}", "\u{202F}", "\u{205F}", "\u{2060}", "\u{3000}", "\u{FEFF}",
    ];
    let non_space_unicode = [
        "\u{00A1}", "ạ", "ệ", "\u{1681}", "\u{200C}", "\u{2013}", "\u{3001}", "\u{FEFE}", "😀",
    ];

    for sp in cleanable_spaces {
        for pad in 0..=17 {
            let prefix = "a".repeat(pad);
            let suffix = "b".repeat(17 - pad);
            let cases = [
                format!("{prefix}{sp}{suffix}"),
                format!("{prefix}{sp}{sp}{suffix}"),
                format!("{sp}{prefix}"),
                format!("{prefix}{sp}"),
            ];
            for opts in all_opts {
                for s in &cases {
                    assert_matches_reference(s, opts);
                }
            }
        }
    }

    for pad in 0..=17 {
        let dbl = format!("{}  {}", "x".repeat(pad), "y".repeat(17 - pad));
        for opts in all_opts {
            assert_matches_reference(&dbl, opts);
        }
    }

    for ch in non_space_unicode {
        for pad in 0..=17 {
            let s = format!("{}{ch}{}", "a".repeat(pad), "b".repeat(17 - pad));
            for opts in all_opts {
                assert_matches_reference(&s, opts);
            }
        }
    }
}

#[test]
fn swar_equivalence_across_tags_newlines_crlf_and_drawings() {
    let all_opts = all_clean_options();
    let edge_cases = [
        "",
        " ",
        "\t",
        "{",
        "{}",
        r"{\i1}",
        r"{\i1}  ",
        r"  {\i1}",
        r"{\i1}  {\i0}",
        r"Hello{unclosed",
        r"Hello  {unclosed",
        r"Hello\r\nWorld",
        "Hello\r\nWorld",
        "  Hello\r\nWorld  ",
        r"A\hB",
        r"A  \h  B",
        r"\h  \N  \h",
        r"{\p1}  m 0 0 l 10 10  {\p0}  after  ",
        r"{\p1}  m 0 0  {\p}  after  ",
        r"{\p1}  m 0 0  {\p-2}  after  ",
        r"{\t(0,500,\p1)}  after  ",
        r"A  {\i1}  \N  {\i0}  B",
        r"A\N\N\NB",
        r"A\n\nB",
        r"A \N \n B",
        r"Tiếng Việt có dấu  \N  dòng hai",
        "Tiếng Việt sạch không cần dọn khoảng trắng ở giữa các từ dài hơn tám byte",
    ];
    for input in edge_cases {
        for opts in all_opts {
            assert_matches_reference(input, opts);
        }
    }
}

#[test]
fn swar_equivalence_across_ellipses_and_fullwidth_chunk_alignments() {
    let all_opts = all_clean_options();
    let tokens = [
        ".",
        "..",
        "...",
        "....",
        ".....",
        "…",
        "……",
        "….",
        ".…",
        "‥",
        "⋯",
        "！",
        "？",
        "：",
        "；",
        "（",
        "）",
        "［",
        "］",
        "＼",
        "｛",
        "｝",
        "０",
        "Ａ",
        "、",
        "。",
        "〜",
        "‼",
        "⁇",
        "⁈",
        "⁉",
        "．",
        "！？．．",
    ];
    for tok in tokens {
        for pad in 0..=17 {
            let prefix = "a".repeat(pad);
            let suffix = "b".repeat(17 - pad);
            let cases = [
                format!("{prefix}{tok}{suffix}"),
                format!("{tok}{prefix}"),
                format!("{prefix}{tok}"),
                format!("  {{\\fnＭＳ}}{prefix}  {tok}  {suffix}  {{\\r}}  "),
                format!("{{\\p1}} m 0..0 l 10..10 {{\\p0}}  {prefix}{tok}  "),
            ];
            for s in &cases {
                for opts in all_opts {
                    assert_matches_reference(s, opts);
                }
            }
        }
    }
}
