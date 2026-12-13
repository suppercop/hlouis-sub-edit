use ass_core::extract_folds;
use ass_core::{AssEvent, AssTime, EditCommand, FoldRange, ScriptFile, parse_ass};
use document::{CommitType, DocumentController};
use tempfile::tempdir;

#[test]
fn open_file_and_reload_preserve_utf16_and_undo_budget_and_clamp_selection() {
    let dir = tempdir().expect("tmp");
    let path = dir.path().join("utf16.ass");
    let ass = "[Script Info]\r\nScriptType: v4.00+\r\n\r\n[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Tiếng Việt\r\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,Line 2\r\n";
    let mut bytes = vec![0xFF, 0xFE];
    for unit in ass.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&path, &bytes).expect("write");

    let mut doc = DocumentController::open_file(&path).expect("open");
    assert_eq!(doc.encoding(), "UTF-16LE");
    assert_eq!(
        doc.script().events().next().expect("ev").text(),
        "Tiếng Việt"
    );

    doc.set_undo_budget(8 * 1024 * 1024, 5);
    doc.set_selection(Some(1), &[1]);

    // Overwrite on disk with a 1-line UTF-8 file and reload.
    let shorter = "[Script Info]\nScriptType: v4.00+\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,OnlyOne\n";
    std::fs::write(&path, shorter).expect("write shorter");
    doc.reload_from_disk().expect("reload");
    assert_eq!(doc.undo_max_bytes(), 8 * 1024 * 1024);
    assert_eq!(doc.active_line(), Some(0));
    assert_eq!(doc.selection(), &[0]);
}

#[test]
fn dirty_flag_clears_on_undo_and_redo_back_to_saved_state() {
    let dir = tempdir().expect("tmp");
    let path = dir.path().join("test.ass");
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        "A",
    ));
    let mut doc = DocumentController::new(s);
    doc.save_as(&path).expect("save");
    assert!(!doc.is_dirty());

    doc.commit(
        "edit",
        EditCommand::ModifyEventText {
            index: 0,
            before: "A".to_owned(),
            after: "B".to_owned(),
        },
        CommitType::TEXT,
    )
    .expect("commit");
    assert!(doc.is_dirty());

    doc.undo().expect("undo");
    assert!(!doc.is_dirty());

    // No-op empty batch must not clear redo or dirty the doc.
    doc.commit("noop", EditCommand::Batch(vec![]), CommitType::TEXT)
        .expect("noop");
    assert!(doc.can_redo());
    assert!(!doc.is_dirty());

    // No-op amend_text must keep redo_descs in sync with UndoHistory::redo_stack.
    doc.amend_text(0, "typing", "temp").expect("amend1");
    doc.amend_text(0, "typing", "A").expect("amend back");
    doc.flush_amend().expect("flush");
    assert!(doc.can_redo());
    assert_eq!(doc.redo_description(), Some("edit"));
    assert!(!doc.is_dirty());
}

#[test]
fn undo_descs_trimmed_on_budget_eviction_and_fold_sync_flushes_amend() {
    let mut s = ScriptFile::new_default();
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(100),
        "A",
    ));
    s.ensure_events_section_mut().push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        "B",
    ));
    let mut doc = DocumentController::new(s);
    doc.set_undo_budget(2048, 2);

    let big = "x".repeat(600);
    for i in 0..8 {
        let prev = doc.script().events().next().expect("ev").text().to_owned();
        doc.commit(
            format!("step {i}"),
            EditCommand::ModifyEventText {
                index: 0,
                before: prev,
                after: format!("{big}_{i}"),
            },
            CommitType::TEXT,
        )
        .expect("commit");
    }
    while doc.undo().expect("undo").is_some() {}
    assert!(doc.undo_description().is_none());

    // sync_folds_to_script must flush active amend so fold `{=1}` prefix is preserved.
    doc.amend_text(0, "typing", "Edited").expect("amend");
    doc.sync_folds_to_script(&[FoldRange {
        id: 1,
        start: 0,
        end: 1,
        collapsed: false,
    }])
    .expect("sync folds");
    doc.flush_amend().expect("flush");
    assert_eq!(extract_folds(doc.script()).len(), 1);
    assert!(
        doc.script()
            .events()
            .next()
            .expect("ev")
            .text()
            .starts_with("{=1}")
    );

    // DocumentController::new must match script.has_bom.
    let no_bom = parse_ass("[Script Info]\n").value;
    let ctrl = DocumentController::new(no_bom);
    assert!(!ctrl.has_bom());
}

#[test]
fn sort_toggle_and_undo_preserve_sparse_folds_on_disk() {
    let dir = tempdir().expect("tmp");
    let path = dir.path().join("fold.ass");
    let raw = concat!(
        "[Script Info]\r\nScriptType: v4.00+\n[Events]\r\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n",
        "Dialogue:0,0:00:05.00,0:00:06.00,Default,,0,0,0,,{=17=10}B\r\n",
        "Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,{=42}A\r\n",
        " [Aegisub Extradata] \r\nData: 42,_aegi_folddata,e1;0;7\r\n",
        "; keep original order\r\nData: 10,custom_plugin,ehello#2cworld\r\n",
        "Data: 17,_aegi_folddata,e0;0;7\r\n[Keep Me]\r\nother\r\n"
    );
    std::fs::write(&path, raw).expect("write");
    let mut doc = DocumentController::open_file(&path).expect("open");
    let original = extract_folds(doc.script());
    assert_eq!(original.len(), 1);
    for _ in 0..2 {
        let cmd = ass_core::wrap_permute_command_preserving_folds(
            doc.script(),
            EditCommand::PermuteEvents(vec![1, 0]),
        );
        doc.commit("sort", cmd, CommitType::ORDER).expect("sort");
    }
    doc.undo().expect("undo second sort");
    doc.save().expect("save sorted");
    let mut reopened = DocumentController::open_file(&path).expect("reopen sorted");
    assert_eq!(extract_folds(reopened.script()), original);
    let sorted = std::fs::read_to_string(&path).expect("read sorted");
    assert!(sorted.contains("{=17}A"));
    assert!(sorted.contains("{=42=10}B"));
    assert!(sorted.ends_with(&raw[raw.find(" [Aegisub Extradata]").expect("header")..]));
    doc.redo().expect("redo second sort");
    doc.undo().expect("undo second sort again");
    assert!(!doc.is_dirty());
    doc.undo().expect("undo first sort");
    doc.save().expect("save original");
    assert_eq!(std::fs::read_to_string(&path).expect("read original"), raw);
    let mut folded = original;
    folded[0].collapsed = true;
    reopened.try_sync_folds_to_script(&folded).expect("toggle");
    reopened.save().expect("save collapsed");
    assert_eq!(
        extract_folds(
            DocumentController::open_file(&path)
                .expect("open collapsed")
                .script()
        ),
        folded
    );
    reopened.undo().expect("undo toggle");
    reopened.save().expect("restore sorted");
    assert_eq!(
        std::fs::read_to_string(&path).expect("read restored"),
        sorted
    );
}
