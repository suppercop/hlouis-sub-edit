//! W4 regression and edge-case tests for `edit-box-ops`.

use ass_core::AssStyle;
use edit_box_ops::{
    EditBoxError, TextSelection, effective_state_at, parse_time_or_frame, toggle_bold,
};
use keyframes::TimeType;

fn two_styles() -> Vec<AssStyle> {
    let raw = "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Plain,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: Strong,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,-1,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n";
    ass_core::parse_ass(raw).value.styles().cloned().collect()
}

#[test]
fn regression_toggle_bold_after_named_r_and_bare_b_matches_effective_state() {
    let styles = two_styles();
    // After `\rStrong\b0`, bare `\b` resets to Strong's bold=true.
    let line = r"{\rStrong\b0}A{\b}BC";
    let pos_c = line.find('C').expect("C");
    assert!(effective_state_at(line, "Plain", &styles, pos_c).bold);

    // Toggling bold at C (after `{\b}`) must turn bold OFF (`\b0`), not ON!
    let toggled = toggle_bold(line, TextSelection::caret(pos_c), "Plain", &styles);
    assert_eq!(toggled.text, r"{\rStrong\b0}A{\b}B{\b0}C");

    // Toggling bold right after `{\b}` (at B) strips the redundant `{\b}` so bold becomes off.
    let pos_b = line.find('B').expect("B");
    let toggled_b = toggle_bold(line, TextSelection::caret(pos_b), "Plain", &styles);
    assert_eq!(toggled_b.text, r"{\rStrong\b0}ABC");
    assert!(!effective_state_at(&toggled_b.text, "Plain", &styles, toggled_b.text.len()).bold);
}

#[test]
fn regression_negative_binary_tag_and_invalid_fs_fallback() {
    // `\b-1` is bold-on in ASS/libass; `\fsabc` is invalid and must preserve previous `\fs60`.
    let line = r"{\b-1\fs60\fsabc}Hello";
    let state = effective_state_at(line, "Default", &[], line.len());
    assert!(state.bold);
    assert!((state.font_size - 60.0).abs() < 1e-6);

    let toggled = toggle_bold(line, TextSelection::caret(line.len()), "Default", &[]);
    assert_eq!(toggled.text, r"{\b-1\fs60\fsabc}Hello{\b0}");
}

#[test]
fn negative_and_overflowing_times_or_frames_return_typed_error() {
    assert!(matches!(
        parse_time_or_frame("-1", true, TimeType::Start, None),
        Err(EditBoxError::InvalidTimeOrFrame(_))
    ));
    assert!(matches!(
        parse_time_or_frame("999999999999", true, TimeType::Start, None),
        Err(EditBoxError::InvalidTimeOrFrame(_))
    ));
    assert!(matches!(
        parse_time_or_frame("-0:00:01.00", false, TimeType::Start, None),
        Err(EditBoxError::InvalidTimeOrFrame(_))
    ));
}
