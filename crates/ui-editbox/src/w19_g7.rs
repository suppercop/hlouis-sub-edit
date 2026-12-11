use super::*;
use ass_core::AssStyle;

fn two_rows() -> (DocumentController, EditBoxState) {
    let mut script = ScriptFile::new_default();
    for (layer, actor) in [(3, "A"), (5, "")] {
        let mut row = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Line");
        row.set_layer(layer);
        row.set_margin_l(layer + 1);
        row.set_margin_r(layer + 2);
        row.set_margin_v(layer + 3);
        row.set_name(actor.to_owned());
        script.ensure_events_section_mut().push_event(row);
    }
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    (doc, state)
}

fn numbers(doc: &DocumentController, index: usize) -> [i32; 4] {
    let ev = doc.script().events().nth(index).expect("row");
    [ev.layer(), ev.margin_l(), ev.margin_r(), ev.margin_v()]
}

#[test]
fn cleared_fields_commit_to_old_row_not_new_selection() {
    let (mut doc, mut state) = two_rows();
    // Cache the stable script address after moving the fixture into this test.
    state.sync_active_line(&doc, None);
    state.layer_buf.clear();
    state.layer_edited_since_focus = true;
    state.margin_l_buf.clear();
    state.margin_l_edited_since_focus = true;
    state.margin_r_buf.clear();
    state.margin_r_edited_since_focus = true;
    state.margin_v_buf.clear();
    state.margin_v_edited_since_focus = true;
    doc.set_selection(Some(1), &[1]);
    assert!(commit_dirty_time_on_line_switch(&mut doc, &mut state, None));
    state.sync_active_line(&doc, None);
    assert_eq!(numbers(&doc, 0), [0; 4]);
    assert_eq!(numbers(&doc, 1), [5, 6, 7, 8]);
    assert_eq!(state.pending_dirty_time_commit_idx, Some(0));
    assert_eq!(state.layer_buf, "5");
    assert!(!state.has_pending_time_edit());
    assert!(state.last_committed_time_edit.is_none());
}

#[test]
fn save_flushes_only_edited_blanks_once_across_selection() {
    let (mut doc, mut state) = two_rows();
    doc.set_selection(Some(0), &[0, 1]);
    state.layer_buf.clear(); // Automatic focus clearing is not an edit.
    assert!(!state.has_pending_time_edit());
    assert!(!state.commit_pending_time_field(&mut doc, None));
    state.margin_r_buf.clear();
    state.margin_r_edited_since_focus = true;
    assert!(state.has_pending_time_edit());
    assert!(state.commit_pending_time_field(&mut doc, None));
    assert_eq!(state.margin_r_buf, "0");
    assert_eq!(numbers(&doc, 0), [3, 4, 0, 6]);
    assert_eq!(numbers(&doc, 1), [5, 6, 0, 8]);
    assert!(!state.has_pending_time_edit());
    assert!(!state.commit_pending_time_field(&mut doc, None));
    doc.undo().expect("undo");
    assert_eq!(numbers(&doc, 0), [3, 4, 5, 6]);
    assert_eq!(numbers(&doc, 1), [5, 6, 7, 8]);
    assert!(!doc.can_undo());
}

#[test]
fn pending_clear_and_time_survive_a_selection_change_before_save() {
    let (mut doc, mut state) = two_rows();
    state.margin_v_buf.clear();
    state.margin_v_edited_since_focus = true;
    "0:00:03.00".clone_into(&mut state.end_buf);
    state.dirty_time_field = Some(TimeFieldKind::End);
    doc.set_selection(Some(1), &[1]);
    assert!(state.commit_pending_time_field(&mut doc, None));
    assert_eq!(numbers(&doc, 0), [3, 4, 5, 0]);
    assert_eq!(numbers(&doc, 1), [5, 6, 7, 8]);
    assert_eq!(
        doc.script().events().next().expect("row").end().as_cs(),
        300
    );
    assert!(!state.has_pending_time_edit());
}

#[test]
fn toolbar_uses_ass_weights_signed_values_and_current_reset_style() {
    let mut script = ScriptFile::new_default();
    for (name, weight) in [("Regular", 400), ("Strong", 700)] {
        let mut style = AssStyle::default();
        style.set_name(name.to_owned());
        style.set_bold(weight);
        style.set_italic(if weight == 700 { -1 } else { 0 });
        script.ensure_styles_section_mut().insert_style(0, style);
    }
    let flags = |text: &str| effective_biu_flags_at(text, "Regular", &script, text.len());
    assert_eq!(flags("Hi"), [false; 4]);
    assert_eq!(flags(r"{\b600}Hi"), [false; 4]);
    assert_eq!(flags(r"{\b700}Hi"), [true, false, false, false]);
    assert_eq!(flags(r"{\b-1\i+1\u -1 \s +1}Hi"), [true; 4]);
    assert_eq!(flags(r"{\b +1 }Hi"), [true, false, false, false]);
    assert_eq!(
        flags(r"{\rStrong\b0\i0}A{\b\i}B"),
        [true, true, false, false]
    );
    assert_eq!(flags(r"{\rStrong\b0\i0}A{\r\b\i}B"), [false; 4]);
    assert_eq!(flags(r"{\t(\b1)}Hi"), [true, false, false, false]);
}

#[test]
fn prefix_matching_actor_coalesces_and_noop_is_not_an_edit() {
    let (mut doc, _) = two_rows();
    doc.set_selection(Some(1), &[0, 1]);
    for actor in ["A", "AB", "AB"] {
        commit_field_for_selection_impl(&mut doc, 1, "change actor", true, |e| {
            e.set_name(actor.to_owned());
        });
    }
    assert!(doc.script().events().all(|e| e.name() == "AB"));
    doc.undo().expect("undo");
    assert_eq!(
        doc.script()
            .events()
            .map(AssEvent::name)
            .collect::<Vec<_>>(),
        ["A", ""]
    );
    assert!(!doc.can_undo());
    doc.redo().expect("redo");
    let rev = doc.revision();
    commit_field_for_selection_impl(&mut doc, 1, "change actor", true, |e| {
        e.set_name("AB".to_owned());
    });
    assert_eq!(doc.revision(), rev);
    assert!(doc.script().events().all(|e| e.name() == "AB"));
}

#[test]
fn margin_keys_and_refocus_start_separate_undo_steps() {
    let (mut doc, mut state) = two_rows();
    for (field, value, gained_focus) in [
        (MARGIN_L, 10, false),
        (MARGIN_R, 11, false),
        (MARGIN_V, 12, false),
        (MARGIN_V, 13, true),
        (MARGIN_V, 14, false),
    ] {
        let ev = NumericBoxEvent {
            commit: Some(value),
            coalesce: true,
            gained_focus,
            ..Default::default()
        };
        assert!(apply_numeric_box_event(&mut doc, &mut state, 0, field, ev));
    }
    for expected in [[3, 10, 11, 12], [3, 10, 11, 6], [3, 10, 5, 6], [3, 4, 5, 6]] {
        doc.undo().expect("undo");
        assert_eq!(numbers(&doc, 0), expected);
    }
    assert!(!doc.can_undo());
}

#[test]
fn large_selection_noop_and_single_different_row_keep_one_burst() {
    let mut script = ScriptFile::new_default();
    let events = script.ensure_events_section_mut();
    for i in 0..2048 {
        let mut row = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(100), "Line");
        row.set_layer(if i == 2046 { 2 } else { 1 });
        events.push_event(row);
    }
    let mut doc = DocumentController::new(script);
    doc.select_all_rows();
    commit_field_for_selection_impl(&mut doc, 0, "change layer", true, |e| {
        e.set_layer(e.layer());
    });
    assert!(!doc.can_undo());
    assert!(!doc.is_dirty());
    for value in [1, 12] {
        commit_field_for_selection_impl(&mut doc, 0, "change layer", true, |e| e.set_layer(value));
    }
    assert!(doc.script().events().all(|e| e.layer() == 12));
    doc.undo().expect("undo");
    for (i, row) in doc.script().events().enumerate() {
        assert_eq!(row.layer(), if i == 2046 { 2 } else { 1 });
    }
    assert!(!doc.can_undo());
}

#[test]
fn toolbar_and_bold_toggle_agree_on_padded_signed_weight() {
    let script = ScriptFile::new_default();
    let text = r"{\b +1 }Hi";
    assert!(effective_biu_flags_at(text, "Default", &script, text.len())[0]);
    let toggled = toggle_bold(text, TextSelection::caret(0), "Default", &[]);
    assert_eq!(toggled.text, "Hi");
}

#[test]
fn backspace_while_focused_is_in_recovery_and_saved_bytes_without_blur() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let shared = Rc::new(RefCell::new(two_rows()));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let (doc, state) = &mut *shared_ui.borrow_mut();
            show_edit_box(ui, doc, state, None, &pal, &cat);
        });
    h.run();
    h.get_by_label("Layer").focus();
    h.run();
    h.key_press(Key::End);
    h.key_press(Key::Backspace);
    h.run();

    let (doc, state) = &mut *shared.borrow_mut();
    assert!(state.has_pending_time_edit());
    assert!(!doc.can_undo());
    // Recovery flushes a clone; the user's in-progress edit stays pending.
    let mut snapshot = DocumentController::new(doc.snapshot_script_with_pending_amend());
    snapshot.set_selection(doc.active_line(), doc.selection());
    assert!(state.clone().commit_pending_time_field(&mut snapshot, None));
    assert_eq!(numbers(&snapshot, 0)[0], 0);
    assert_eq!(numbers(doc, 0)[0], 3);
    assert!(state.has_pending_time_edit());
    assert!(state.commit_pending_time_field(doc, None));
    let bytes = doc
        .encode_script_strict("UTF-8", false)
        .expect("save bytes");
    let saved = ass_core::parse_ass(std::str::from_utf8(&bytes).expect("utf8")).value;
    assert_eq!(
        saved.events().map(AssEvent::layer).collect::<Vec<_>>(),
        [0, 5]
    );
    assert!(!state.has_pending_time_edit());
}

#[test]
fn clearing_a_field_preserves_text_still_in_the_amend_buffer() {
    let (mut doc, mut state) = two_rows();
    doc.set_selection(Some(0), &[0, 1]);
    doc.amend_text(0, "typing", "New text").expect("amend");
    state.margin_l_buf.clear();
    state.margin_l_edited_since_focus = true;
    assert!(state.commit_pending_time_field(&mut doc, None));
    assert_eq!(doc.effective_event_text(0), Some("New text"));
    doc.undo().expect("undo margin");
    assert_eq!(numbers(&doc, 0), [3, 4, 5, 6]);
    assert_eq!(doc.effective_event_text(0), Some("New text"));
    doc.undo().expect("undo typing");
    assert_eq!(doc.effective_event_text(0), Some("Line"));
}

#[test]
fn unchanged_parsed_numeric_rows_keep_their_original_bytes() {
    let raw = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0000,0000,0000,,One\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0000,0000,0000,,Two\n";
    let mut doc = DocumentController::new(ass_core::parse_ass(raw).value);
    doc.select_all_rows();
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    let original = ass_core::serialize_ass_bytes(doc.script());
    state.margin_l_buf.clear();
    state.margin_l_edited_since_focus = true;
    assert!(!state.commit_pending_time_field(&mut doc, None));
    assert!(!state.has_pending_time_edit());
    assert!(!doc.can_undo());
    assert_eq!(ass_core::serialize_ass_bytes(doc.script()), original);
}
