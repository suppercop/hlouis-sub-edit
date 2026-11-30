use ass_core::{parse_ass, serialize_ass};
use script_props::{
    ResCheckPolicy, ResMismatchDecision, ScriptProperties, YCbCrMatrix, check_resolution_mismatch,
};

#[test]
fn ycbcr_case_insensitive_newline_sanitization_and_res_check_never_policy() {
    assert_eq!(YCbCrMatrix::from_ass("tv.709"), YCbCrMatrix::Tv709);
    assert_eq!(YCbCrMatrix::from_ass("TV.240m"), YCbCrMatrix::Tv240m);

    let mut script = parse_ass("[Script Info]\nPlayResX: 1920\nPlayResY: 1080\n").value;
    let mut props = ScriptProperties::from_script(&script);
    assert_eq!(
        check_resolution_mismatch(&props, 1280, 720, false, ResCheckPolicy::Never),
        ResMismatchDecision::NoAction
    );

    props.title = Some("My Show\nPlayResX: 9999\n[Events]".to_owned());
    let edit = props.build_edit(&script).expect("edit");
    edit.apply(&mut script).expect("apply");
    let reparsed = parse_ass(&serialize_ass(&script)).value;
    assert_eq!(
        reparsed.script_info().expect("info").get("PlayResX"),
        Some("1920")
    );
    assert!(
        reparsed
            .script_info()
            .expect("info")
            .get("WrapStyle")
            .is_none(),
        "absent WrapStyle must not be synthesized"
    );
}
