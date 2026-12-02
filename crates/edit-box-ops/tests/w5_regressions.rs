//! W5 regression and edge-case tests for `edit-box-ops`.

use edit_box_ops::{TextSelection, effective_state_at, set_alignment, set_font_size};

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
