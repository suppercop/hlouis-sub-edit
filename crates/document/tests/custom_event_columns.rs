//! The pending edit and the on-disk Save As must retain the same custom cells.
use ass_core::{parse_ass, serialize_ass};
use document::DocumentController;

#[test]
fn save_as_after_typing_keeps_opaque_event_fields_and_one_undo() {
    let source = include_str!("../../ass-core/tests/fixtures/custom-columns.ass");
    let mut doc = DocumentController::new(parse_ass(source).value);
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("edited.ass");
    let edited = "QA custom event A edited";
    let expected = source.replace("QA custom event A", edited);

    doc.amend_text(0, "typing", "QA custom event A edit")
        .unwrap();
    doc.amend_text(0, "typing", edited).unwrap();
    assert_eq!(
        serialize_ass(&doc.snapshot_script_with_pending_amend()),
        expected
    );
    doc.save_as(&path).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    assert!(!doc.is_dirty());
    assert!(doc.undo().unwrap().is_some());
    assert_eq!(serialize_ass(doc.script()), source);
    assert!(!doc.can_undo());
    assert!(doc.redo().unwrap().is_some());
    assert_eq!(serialize_ass(doc.script()), expected);
    assert!(!doc.is_dirty());
}
