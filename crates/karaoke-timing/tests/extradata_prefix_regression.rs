use ass_core::{
    AssEvent, AssTime, EditCommand, KaraokeKind, extradata::event_extradata_prefix_len,
};
use karaoke_timing::KaraokeTimingController;

fn make_event(start_ms: u64, end_ms: u64, text: &str) -> AssEvent {
    AssEvent::dialogue(
        AssTime::from_ms_rounded(start_ms),
        AssTime::from_ms_rounded(end_ms),
        text,
    )
}

#[test]
fn plain_line_with_extradata_prefix_keeps_prefix_at_byte_zero() {
    let ev = make_event(0, 2000, "{=12}Xin chào");
    let mut ctrl = KaraokeTimingController::from_event(0, &ev);
    let rebuilt = ctrl.rebuild_text();
    assert!(
        rebuilt.starts_with("{=12}{\\k200}Xin chào"),
        "expected {{=12}} before \\k200, got {rebuilt:?}"
    );
    assert_eq!(event_extradata_prefix_len(&rebuilt), 5);

    let cmd = ctrl.commit(ev.text());
    match cmd {
        Some(EditCommand::ModifyEventText { after, .. }) => {
            assert_eq!(after, "{=12}{\\k200}Xin chào");
        }
        other => panic!("expected ModifyEventText, got {other:?}"),
    }
}

#[test]
fn multi_id_extradata_prefix_is_preserved_at_byte_zero() {
    let ev = make_event(0, 2000, "{=1=2}Xin chào");
    let mut ctrl = KaraokeTimingController::from_event(0, &ev);
    let rebuilt = ctrl.rebuild_text();
    assert_eq!(rebuilt, "{=1=2}{\\k200}Xin chào");
    assert_eq!(event_extradata_prefix_len(&rebuilt), 6);
    assert!(ctrl.commit(ev.text()).is_some());
}

#[test]
fn existing_karaoke_with_extradata_prefix_survives_all_operations() {
    let raw = "{=12}{\\k50}Xin {\\k150}chào";
    let ev = make_event(0, 2000, raw);

    // 1. Untouched line stays byte-identical
    let mut untouched = KaraokeTimingController::from_event(0, &ev);
    assert_eq!(untouched.rebuild_text(), raw);
    assert!(untouched.commit(raw).is_none());

    // 2. Split syllable 0
    let mut split_ctrl = KaraokeTimingController::from_event(0, &ev);
    split_ctrl.split_at(0, 1).expect("split syllable 0");
    let after_split = split_ctrl.rebuild_text();
    assert!(
        after_split.starts_with("{=12}{\\k"),
        "split moved prefix: {after_split:?}"
    );
    assert_eq!(event_extradata_prefix_len(&after_split), 5);

    // 3. Merge syllables 0..=1
    let mut join_ctrl = KaraokeTimingController::from_event(0, &ev);
    join_ctrl.join_range(0, 1).expect("join syllables 0..=1");
    let after_join = join_ctrl.rebuild_text();
    assert!(
        after_join.starts_with("{=12}{\\k"),
        "join moved prefix: {after_join:?}"
    );
    assert_eq!(event_extradata_prefix_len(&after_join), 5);

    // 4. Kind switch
    let mut kind_ctrl = KaraokeTimingController::from_event(0, &ev);
    kind_ctrl
        .set_tag_type(KaraokeKind::Kf, None)
        .expect("switch to kf");
    let after_kind = kind_ctrl.rebuild_text();
    assert!(
        after_kind.starts_with("{=12}{\\kf"),
        "kind switch moved prefix: {after_kind:?}"
    );
    assert_eq!(event_extradata_prefix_len(&after_kind), 5);

    // 5. Drag boundary 1
    let mut drag_ctrl = KaraokeTimingController::from_event(0, &ev);
    drag_ctrl.begin_drag_boundary(1).expect("begin drag");
    drag_ctrl.update_drag_boundary(800, &[], 0, true);
    drag_ctrl.end_drag_boundary();
    let after_drag = drag_ctrl.rebuild_text();
    assert!(
        after_drag.starts_with("{=12}{\\k80}Xin {\\k120}chào"),
        "drag moved prefix: {after_drag:?}"
    );
}
