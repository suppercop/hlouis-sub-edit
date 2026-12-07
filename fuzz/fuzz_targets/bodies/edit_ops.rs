use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass_bytes};
use edit_ops::{
    CpsOptions, PasteOverMask, SortKey, comment_selected, copy_lines, cut_lines, delete_selected,
    duplicate_selected, event_metrics, move_selection_down, move_selection_up,
    parse_clipboard_lines, paste_lines, paste_over, stable_sort, swap_lines,
    toggle_comment_selected,
};

pub fn run(data: &[u8]) {
    let (parsed, _) = parse_ass_bytes(data);
    let script = parsed.value;
    let count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let sel: Vec<usize> = (0..count.min(16)).collect();

    if let Ok(copied) = copy_lines(&script, &sel) {
        let _ = parse_clipboard_lines(&copied);
        let _ = paste_lines(&script, 0, &copied);
        let _ = paste_over(&script, &sel, &copied, PasteOverMask::all());
    }

    let raw_str = String::from_utf8_lossy(data);
    let _ = parse_clipboard_lines(&raw_str);
    let _ = paste_lines(&script, count, &raw_str);
    let _ = paste_over(&script, &sel, &raw_str, PasteOverMask::times_only());

    let _ = cut_lines(&script, &sel);
    let _ = duplicate_selected(&script, &sel);
    let _ = delete_selected(&script, &sel);
    let _ = move_selection_up(&script, &sel);
    let _ = move_selection_down(&script, &sel);
    let _ = comment_selected(&script, &sel);
    let _ = toggle_comment_selected(&script, &sel);
    if count >= 2 {
        let _ = swap_lines(&script, 0, count.min(16) - 1);
    }
    for key in [
        SortKey::Start,
        SortKey::End,
        SortKey::Style,
        SortKey::Actor,
        SortKey::Effect,
        SortKey::Layer,
    ] {
        let _ = stable_sort(&script, key, false, Some(&sel));
        let _ = stable_sort(&script, key, true, None);
    }

    for ev in script.events().take(32) {
        let m = event_metrics(ev, CpsOptions::default());
        assert!(m.cps.is_finite());
    }

    // Invariant: `stable_sort` preserves event count and `{=id}` prefixes.
    let mut inv = ScriptFile::new_default();
    let snippet: String = raw_str
        .chars()
        .take(64)
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect();
    let sec = inv.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(500),
        format!("{{=11}}B {snippet}"),
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        format!("{{=22}}A {snippet}"),
    ));
    if let Ok(cmd) = stable_sort(&inv, SortKey::Start, false, None) {
        let mut sorted = inv;
        if cmd.apply(&mut sorted).is_ok() {
            let texts: Vec<&str> = sorted.events().map(AssEvent::text).collect();
            assert_eq!(texts.len(), 2);
            assert!(texts[0].starts_with("{=22}"));
            assert!(texts[1].starts_with("{=11}"));
        }
    }
}
