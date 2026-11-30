use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile};
use style_editor::{StyleDraft, apply_style_edit, prepare_delete_style};

#[test]
fn style_draft_sanitizes_newlines_nan_preserves_regular_weight_and_detects_r_tag_usage() {
    let mut regular = AssStyle::default();
    regular.set_name("Regular400");
    regular.set_bold(400);
    let mut draft = StyleDraft::from_style(&regular);
    assert!(!draft.bold, "Bold: 400 (Regular) must not become bold");

    draft.name = "Main\nInjected".to_owned();
    draft.fontname = "Arial\r\nBad".to_owned();
    draft.fontsize = f64::NAN;
    draft.validate_and_clamp().expect("validate");
    assert!(!draft.name.contains('\n'));
    assert!(!draft.fontname.contains('\n'));
    assert!(draft.fontsize.is_finite());

    let mut script = ScriptFile::new_default();
    let mut sign = AssStyle::default();
    sign.set_name("Sign");
    script.ensure_styles_section_mut().insert_style(1, sign);
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(100),
            r"{\t(0,500,\rSign)}Hi",
        ));

    let plan = prepare_delete_style(&script, "Sign").expect("plan");
    assert_eq!(plan.in_use_event_count, 1);

    // Case-insensitive duplicate name must be rejected on rename.
    let mut sign_draft = StyleDraft::from_style(script.styles().nth(1).expect("sign"));
    sign_draft.name = "default".to_owned();
    assert!(apply_style_edit(&script, "Sign", &mut sign_draft, true).is_err());
}
