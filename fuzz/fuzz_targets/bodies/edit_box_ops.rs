use ass_core::{AssEvent, AssStyle, AssTime, ScriptFile, parse_ass_bytes};
use edit_box_ops::{
    ShiftEnterMode, TextSelection, active_line_metrics, autocomplete_actors, autocomplete_effects,
    autocomplete_styles, default_fallback_timecodes, effective_state_at, format_time_or_frame,
    handle_shift_enter, insert_hard_newline, insert_hard_space, parse_time_or_frame, set_alignment,
    set_alpha, set_color, set_font_name, set_font_size, toggle_bold, toggle_italic,
    toggle_strikeout, toggle_underline,
};
use edit_ops::CpsOptions;
use keyframes::TimeType;

fn check_result(res: &edit_box_ops::TextEditResult) {
    assert!(res.selection.start <= res.selection.end);
    assert!(res.selection.end <= res.text.len());
    assert!(res.text.is_char_boundary(res.selection.start));
    assert!(res.text.is_char_boundary(res.selection.end));
}

pub fn run(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    let len = s.len();
    let start_raw = usize::from(*data.first().unwrap_or(&0)) % len.saturating_add(1);
    let end_raw = usize::from(*data.get(1).unwrap_or(&0)) % len.saturating_add(1);
    let sel = TextSelection::clamped(start_raw, end_raw, &s);
    assert!(sel.start <= sel.end && sel.end <= len);
    assert!(s.is_char_boundary(sel.start) && s.is_char_boundary(sel.end));

    let styles = [AssStyle::default()];
    let _ = effective_state_at(&s, "Default", &styles, sel.start);

    check_result(&toggle_bold(&s, sel, "Default", &styles));
    check_result(&toggle_italic(&s, sel, "Default", &styles));
    check_result(&toggle_underline(&s, sel, "Default", &styles));
    check_result(&toggle_strikeout(&s, sel, "Default", &styles));
    check_result(&set_font_name(&s, sel, "Arial"));
    check_result(&set_font_size(&s, sel, 42.5));
    let _ = set_color(&s, sel, 1, 255, 255, 255);
    let _ = set_alpha(&s, sel, 1, 0x80);
    let _ = set_alignment(&s, sel, 5);
    check_result(&insert_hard_newline(&s, sel));
    check_result(&insert_hard_space(&s, sel));
    let _ = handle_shift_enter(&s, sel, ShiftEnterMode::InsertHardNewline);

    let tc = default_fallback_timecodes();
    let first_line = s.lines().next().unwrap_or("");
    let _ = parse_time_or_frame(first_line, false, TimeType::Start, Some(&tc));
    let _ = parse_time_or_frame(first_line, true, TimeType::Start, Some(&tc));
    let _ = format_time_or_frame(AssTime::from_cs(1234), false, TimeType::Start, Some(&tc));

    let (parsed, _) = parse_ass_bytes(data);
    let script: ScriptFile = parsed.value;
    let _ = autocomplete_styles(&script, first_line, 16);
    let _ = autocomplete_actors(&script, first_line, 16);
    let _ = autocomplete_effects(&script, first_line, 16);
    let ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), s.as_ref());
    let _ = active_line_metrics(&ev, CpsOptions::default());

    // Invariant: toggling bold / font on `{=42}...` preserves valid char-boundary selection and `{=42}`.
    let body: String = s
        .chars()
        .take(64)
        .filter(|c| !matches!(c, '{' | '}' | '\r' | '\n'))
        .collect();
    let prefixed = format!("{{=42}}{body}");
    let psel = TextSelection::clamped(5, prefixed.len(), &prefixed);
    let bolded = toggle_bold(&prefixed, psel, "Default", &styles);
    check_result(&bolded);
    let fonted = set_font_name(&prefixed, psel, "Segoe UI");
    check_result(&fonted);
    assert!(fonted.text.contains("42"));
}
