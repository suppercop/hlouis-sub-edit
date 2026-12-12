use keyframes::{KeyframeError, KeyframeFormat, parse_keyframes};

#[test]
fn t24_qpfile_rejects_bad_qp_and_trailing_garbage_with_line_number() {
    // Valid first line establishes Qpfile format; invalid 3rd token on line 2 must error with line 2.
    let err = parse_keyframes("0 I -1\n24 I bad_qp garbage\n")
        .expect_err("bad qp token must not be accepted silently");
    match err {
        KeyframeError::InvalidKeyframeLine { line, .. } => assert_eq!(line, 2),
        other => panic!("expected InvalidKeyframeLine at line 2, got {other:?}"),
    }

    // Valid qp followed by non-comment trailing token on line 3 must error with line 3.
    let err2 = parse_keyframes("0 I -1\n12 P 20\n24 I 18 garbage\n")
        .expect_err("trailing garbage after qp must not be accepted silently");
    match err2 {
        KeyframeError::InvalidKeyframeLine { line, .. } => assert_eq!(line, 3),
        other => panic!("expected InvalidKeyframeLine at line 3, got {other:?}"),
    }

    // Single-line garbage qpfile must not be recognized as valid qpfile.
    assert!(
        parse_keyframes("24 I bad_qp garbage\n").is_err(),
        "single-line qpfile with bad_qp must fail"
    );
    assert!(
        parse_keyframes("24 I 18 garbage\n").is_err(),
        "single-line qpfile with trailing garbage after qp must fail"
    );
}

#[test]
fn t24_qpfile_accepts_valid_x264_and_aegisub_lines_and_comments() {
    let valid = "\
# x264 / Aegisub qpfile
0 I -1
12 P -1 # auto qp with hash comment
24 K ; aegisub chapter keyframe
36 i 18
48 B 24 ; explicit qp with semicolon comment
60 b 30 #trailing_no_space
72 k
";
    let (kfs, fmt) = parse_keyframes(valid).expect("valid qpfile must parse");
    assert_eq!(fmt, KeyframeFormat::Qpfile);
    assert_eq!(kfs, vec![0, 24, 36, 72]);
}
