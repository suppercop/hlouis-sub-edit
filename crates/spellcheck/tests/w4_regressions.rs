//! W4 regression and equivalence tests for `spellcheck`.

use spellcheck::{HunspellDict, SpellChecker, SpellLanguage, extract_words};

#[test]
fn regression_p_inside_t_transform_does_not_suppress_spellcheck() {
    let checker = SpellChecker::with_bundled();
    let line = r"{\t(0,500,\p1)}This subtitl is wrong.";
    let errs = checker.check_line(line, &SpellLanguage::En, 5);
    assert_eq!(errs.len(), 1, "expected subtitl flagged: {errs:?}");
    assert_eq!(errs[0].word, "subtitl");
}

#[test]
fn regression_headerless_dic_does_not_drop_first_word() {
    let dic = "alpha\nbeta\ngamma\n";
    let dict = HunspellDict::from_str("", dic);
    assert_eq!(dict.stem_count(), 3);
    assert!(dict.check("alpha"));
    assert!(dict.check("beta"));
    assert!(dict.check("gamma"));
    assert!(!dict.check("delta"));
}

#[test]
fn crlf_emoji_and_multibyte_utf8_word_extraction() {
    let text = "Xin chào 🎵\r\n{\\an8}thế giới!\r\n";
    let toks = extract_words(text);
    let words: Vec<&str> = toks.iter().map(|t| t.text).collect();
    assert_eq!(words, vec!["Xin", "chào", "thế", "giới"]);
    for t in &toks {
        assert_eq!(&text[t.start..t.end], t.text);
    }
}

#[test]
fn hunspell_stack_buffer_and_heap_fallback_agree_on_long_words() {
    let aff = "PFX U Y 1\nPFX U 0 un .\nSFX S Y 1\nSFX S 0 s .\n";
    let long_stem = "a".repeat(70);
    let dic = format!("2\nvalid/US\n{long_stem}/US\n");
    let dict = HunspellDict::from_str(aff, &dic);
    assert!(dict.check("unvalids"));
    assert!(dict.check(&format!("un{long_stem}s")));
    assert!(!dict.check(&format!("un{long_stem}x")));
}
