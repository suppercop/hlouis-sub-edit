use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass_bytes};
use hlouis_tools::{
    BlurGlowConfig, CleanOptions, ClipShapeConfig, FadeWorksConfig, apply_auto_leadin,
    apply_blur_and_glow, apply_clip_shape, apply_fadeworks, build_style_counts, clean_line_into,
    clean_override_tags, clean_override_text, clean_whitespace, find_overlapping_lines,
    preview_clean, quick_select_by_style, strip_override_tags, strip_override_text,
};

pub fn run(data: &[u8]) {
    let s = String::from_utf8_lossy(data);
    let cleaned = clean_override_text(&s);
    assert!(std::str::from_utf8(cleaned.as_bytes()).is_ok());

    let stripped = strip_override_text(&s);
    assert!(std::str::from_utf8(stripped.as_bytes()).is_ok());

    let mut clean_buf = String::new();
    let _ = clean_line_into(&s, CleanOptions::default(), &mut clean_buf);
    assert!(std::str::from_utf8(clean_buf.as_bytes()).is_ok());

    let (parsed, _) = parse_ass_bytes(data);
    let script = parsed.value;
    let count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let sel: Vec<usize> = (0..count.min(16)).collect();
    let sel_set: std::collections::BTreeSet<usize> = sel.iter().copied().collect();

    let _ = build_style_counts(&script);
    let _ = quick_select_by_style(&script, 0, true);
    let _ = preview_clean(&script, &sel_set, CleanOptions::default());
    let _ = clean_whitespace(&script, &sel_set, CleanOptions::default());
    let _ = clean_override_tags(&script, &sel);
    let _ = strip_override_tags(&script, &sel);
    let _ = apply_auto_leadin(&script, &sel);
    let _ = apply_fadeworks(&script, &sel, 24.0, &FadeWorksConfig::default());
    let _ = apply_clip_shape(&script, &sel, &ClipShapeConfig::default());
    let _ = apply_blur_and_glow(&script, &sel, &BlurGlowConfig::default());
    let _ = find_overlapping_lines(&script, &sel);

    // Non-tag text invariant on well-formed ASS lines.
    let plain: String = s
        .chars()
        .take(64)
        .filter(|c| !matches!(c, '{' | '}' | '\\' | '\r' | '\n'))
        .collect();
    let line = format!("{{\\pos(10,20)\\b1}}{plain}{{\\b0}}");
    assert_eq!(strip_override_text(&line), plain);

    let mut s_inv = ScriptFile::new_default();
    s_inv
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            line,
        ));
    let _ = apply_fadeworks(&s_inv, &[0], 24.0, &FadeWorksConfig::default());
}
