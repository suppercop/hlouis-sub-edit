//! W5 regression and exhaustive Unicode equivalence tests for `spellcheck`.

use spellcheck::{
    HunspellDict, SpellChecker, SpellLanguage, ToneStyle, extract_words, find_tone_changes, to_nfc,
};

#[test]
fn regression_chained_iconv_ascii_to_non_ascii_to_ascii() {
    let aff = "ICONV 2\nICONV ae æ\nICONV æ e\n";
    let dic = "1\ncet\n";
    let dict = HunspellDict::from_str(aff, dic);
    assert!(
        dict.check("caet"),
        "chained ICONV (ae -> æ -> e) must normalize 'caet' to 'cet'"
    );
}

#[test]
fn equivalence_unicode_byte_fast_paths_match_char_predicates_all_codepoints() {
    // Verify that every Unicode scalar value in the 2-byte and 3-byte fast-path ranges of
    // `tokenize.rs` (`0xC3..=0xC6` excluding ×/÷, `0xE1 0xB8..=0xBF`, `0xE1 0xBA..=0xBB`)
    // matches `char::is_whitespace` and `char::is_alphabetic` identically.
    let mut buf = [0u8; 4];
    for cp in 0u32..=0x10_FFFF {
        let Some(ch) = char::from_u32(cp) else {
            continue;
        };
        let s = ch.encode_utf8(&mut buf);
        let b = s.as_bytes();

        if b.len() == 1 {
            let fast_ws = b[0] == b' ' || b[0].is_ascii_whitespace() || b[0] == 0x0B;
            assert_eq!(fast_ws, ch.is_whitespace(), "ASCII ws mismatch U+{cp:04X}");
        }
        if (0xC3..=0xC6).contains(&b[0]) {
            assert!(!ch.is_whitespace(), "U+{cp:04X} in 0xC3..=0xC6 is ws");
            if !(b[0] == 0xC3 && (b[1] == 0x97 || b[1] == 0xB7)) {
                assert!(ch.is_alphabetic(), "U+{cp:04X} in 0xC3..=0xC6 not alpha");
            }
        }
        if b[0] == 0xE1 && b.len() >= 2 && b[1] >= 0xB8 {
            assert!(!ch.is_whitespace(), "U+{cp:04X} in 0xE1 0xB8.. is ws");
            if b[1] == 0xBA || b[1] == 0xBB {
                assert!(ch.is_alphabetic(), "U+{cp:04X} in 0xE1 0xBA..BB not alpha");
            }
        }
    }
}

#[test]
fn equivalence_tokenizer_contractions_acronyms_and_combining_marks() {
    let line = r"{\an8}Don't stop ’OK’ 'NASA' FBI 1080p Tiếng\hViệt\Nhttps://a.b user@x.y";
    let toks = extract_words(line);
    let words: Vec<&str> = toks.iter().map(|t| t.text).collect();
    assert_eq!(words, vec!["Don't", "stop", "Tiếng", "Việt"]);
    for t in &toks {
        assert_eq!(&line[t.start..t.end], t.text);
    }

    // NFD combining marks are preserved in tokens and normalized by to_nfc.
    let nfd = "Tie\u{0302}\u{0301}ng";
    let nfd_toks = extract_words(nfd);
    assert_eq!(nfd_toks.len(), 1);
    assert_eq!(to_nfc(nfd_toks[0].text), "Tiếng");
}

#[test]
fn suggest_indexed_returns_expected_en_and_vi_corrections() {
    let checker = SpellChecker::with_bundled();
    let en = checker.suggest("speling", &SpellLanguage::En, 5);
    assert!(en.iter().any(|w| w == "spelling"), "got {en:?}");
    let vi = checker.suggest("đầux", &SpellLanguage::Vi, 5);
    assert!(vi.iter().any(|w| w == "đầu"), "got {vi:?}");
}

#[test]
fn ass_07_r_and_r_style_clear_drawing_mode_for_spellcheck() {
    let checker = SpellChecker::with_bundled();

    let line = r"{\p1}m 0 0 l 10 10{\r}Hello wrld";
    let words: Vec<&str> = extract_words(line).into_iter().map(|t| t.text).collect();
    assert_eq!(words, vec!["Hello", "wrld"]);
    let errs = checker.check_line(line, &SpellLanguage::En, 5);
    assert_eq!(errs.len(), 1, "expected wrld flagged after \\r: {errs:?}");
    assert_eq!(errs[0].word, "wrld");

    let named = r"{\p1}m 0 0 l 20 20{\rSign}Second wrld";
    let named_words: Vec<&str> = extract_words(named).into_iter().map(|t| t.text).collect();
    assert_eq!(named_words, vec!["Second", "wrld"]);

    let same_block = r"{\p1\r}Visible{\r\p1}Hidden{\p1\rSign\p2}SkipMe{\r*Alt}Shown";
    let same_words: Vec<&str> = extract_words(same_block)
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert_eq!(same_words, vec!["Visible", "Shown"]);

    let paren_style = r"{\rStyle (Top\p1}skipme{\p1}m 0 0{\rStyle (Top)}Back";
    let paren_words: Vec<&str> = extract_words(paren_style)
        .into_iter()
        .map(|t| t.text)
        .collect();
    assert_eq!(paren_words, vec!["Back"]);

    // VSFilterMod `\rnd*` and `\r` inside `\t(...)` must NOT exit active drawing mode.
    assert_eq!(
        extract_words(r"{\p1\rnd10\rndx1.5\rnds2}drawing words"),
        [] as [spellcheck::WordToken<'_>; 0]
    );
    assert_eq!(
        extract_words(r"{\p1\t(0,500,\r)}drawing words"),
        [] as [spellcheck::WordToken<'_>; 0]
    );

    // Tone check shares `for_each_plain_segment` and must resume after `\r`.
    let vn = r"{\p1}m 0 0{\r}hoà bình";
    let changes = find_tone_changes(vn, ToneStyle::Traditional);
    assert_eq!(changes.len(), 1, "expected hoà tone change after \\r");
    assert_eq!(changes[0].converted, "hòa");
}

#[test]
fn w24_e8_single_vietnamese_alphabet_letters_not_flagged() {
    let checker = SpellChecker::with_bundled();
    let letters_composed = "ă â đ ê ô ơ ư Ă Â Đ Ê Ô Ơ Ư";
    let letters_decomposed = "a\u{0306} a\u{0302} đ e\u{0302} o\u{0302} o\u{031B} u\u{031B} \
         A\u{0306} A\u{0302} Đ E\u{0302} O\u{0302} O\u{031B} U\u{031B}";

    for lang in [SpellLanguage::Vi, SpellLanguage::Auto] {
        let composed_errs = checker.check_line(letters_composed, &lang, 5);
        assert!(
            composed_errs.is_empty(),
            "E8 ({lang:?}): standalone Vietnamese NFC letters should not be flagged: {composed_errs:?}"
        );
        let decomposed_errs = checker.check_line(letters_decomposed, &lang, 5);
        assert!(
            decomposed_errs.is_empty(),
            "E8 ({lang:?}): standalone Vietnamese NFD letters should not be flagged: {decomposed_errs:?}"
        );

        let mixed = checker.check_line("ă xkcdq", &lang, 5);
        assert_eq!(
            mixed.len(),
            1,
            "real typo must still be flagged in {lang:?}"
        );
        assert_eq!(mixed[0].word, "xkcdq");
    }
}
