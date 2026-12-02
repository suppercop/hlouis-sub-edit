//! Tests for Hunspell `COMPOUNDRULE` and `MAP` support.

use spellcheck::HunspellDict;

#[test]
fn compoundrule_supports_star_and_question_quantifiers_and_onlyincompound() {
    let aff = "\
SET UTF-8
ONLYINCOMPOUND c
COMPOUNDRULE 3
COMPOUNDRULE a*b
COMPOUNDRULE p?xy
COMPOUNDRULE n*1t
SFX S Y 1
SFX S 0 s .
";
    let dic = "\
11
note/ac
book/bS
pad/b
mini/p
sub/x
title/y
1/nc1
2/nc
0/nc
st/tc
th/tc
";
    let dict = HunspellDict::from_str(aff, dic);

    // ONLYINCOMPOUND stems are rejected standalone
    assert!(!dict.check("note"));
    assert!(!dict.check("st"));
    assert!(!dict.check("1"));

    // Standard stems still work standalone
    assert!(dict.check("book"));
    assert!(dict.check("books"));

    // a*b: 2-part and 3-part compounds (and titlecase/uppercase)
    assert!(dict.check("notebook"));
    assert!(dict.check("Notebook"));
    assert!(dict.check("NOTEBOOK"));
    assert!(dict.check("notenotebook"));
    assert!(dict.check("notepad"));
    // Affixed compound part (book + SFX S)
    assert!(dict.check("notebooks"));
    // Wrong order rejected
    assert!(!dict.check("booknote"));

    // p?xy: optional prefix part
    assert!(dict.check("subtitle"));
    assert!(dict.check("minisubtitle"));
    assert!(!dict.check("miniminisubtitle"));

    // n*1t: ordinal numbers (1st, 21st, 201st)
    assert!(dict.check("1st"));
    assert!(dict.check("21st"));
    assert!(dict.check("201st"));
    assert!(!dict.check("2st"));
}

#[test]
fn compoundrule_parenthesized_flags_work() {
    let aff = "\
SET UTF-8
COMPOUNDRULE 1
COMPOUNDRULE (a)*(b)
";
    let dic = "\
2
sun/a
light/b
";
    let dict = HunspellDict::from_str(aff, dic);
    assert!(dict.check("sunlight"));
    assert!(dict.check("sunsunlight"));
    assert!(!dict.check("lightsun"));
}

#[test]
fn map_suggests_single_multi_position_and_multichar_equivalents() {
    let aff = "\
SET UTF-8
NOSUGGEST !
MAP 6
MAP eéèêế
MAP iïíì
MAP (ss)ß
MAP (ae)ä
MAP aàáâ
MAP oòóôơ
";
    let dic = "\
7
café
naïve
résumé
straße
käse
tiếng
secreté/!
";
    let dict = HunspellDict::from_str(aff, dic);

    // Single-position diacritic MAP
    let s1 = dict.suggest("cafe", 5);
    assert_eq!(s1.first().map(String::as_str), Some("café"));

    // Title-case preservation
    let s1_title = dict.suggest("Cafe", 5);
    assert_eq!(s1_title.first().map(String::as_str), Some("Café"));

    // Multi-position diacritic MAP (2 substitutions: e -> é twice)
    let s2 = dict.suggest("resume", 5);
    assert_eq!(s2.first().map(String::as_str), Some("résumé"));

    // Multi-char parenthesized MAP: (ss) <-> ß and (ae) <-> ä
    let s3 = dict.suggest("strasse", 5);
    assert_eq!(s3.first().map(String::as_str), Some("straße"));

    let s4 = dict.suggest("kaese", 5);
    assert_eq!(s4.first().map(String::as_str), Some("käse"));

    // Vietnamese diacritic MAP
    let s5 = dict.suggest("tieng", 5);
    assert_eq!(s5.first().map(String::as_str), Some("tiếng"));

    // NOSUGGEST flag still respected for MAP candidates
    let s_no = dict.suggest("secrete", 5);
    assert!(!s_no.iter().any(|w| w == "secreté"));
}
