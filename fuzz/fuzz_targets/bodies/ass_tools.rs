use ass_core::{AssEvent, AssTime, ScriptFile, parse_ass_bytes};
use ass_tools::{
    AspectRatioMode, FindReplaceOptions, JoinMode, MatchMode, ResampleOptions, SearchField,
    SearchScope, SelectField, SelectLinesOptions, SelectionAction, ShiftAffect, ShiftAmount,
    ShiftDirection, ShiftOptions, ShiftTarget, SplitMode, TppOptions, find_and_replace, join_lines,
    merge_syllables, parse_karaoke_syllables, rebuild_karaoke_line, resample_resolution,
    select_lines, shift_times, split_line, split_selected_by_karaoke, split_syllable,
    timing_post_process,
};
use std::collections::BTreeSet;

pub fn run(data: &[u8]) {
    let (parsed, _) = parse_ass_bytes(data);
    let script = parsed.value;
    let count = script
        .events_section()
        .map_or(0, ass_core::EventsSection::event_count);
    let sel: BTreeSet<usize> = (0..count.min(16)).collect();

    let shift_opts = ShiftOptions {
        amount: ShiftAmount::TimeCs(25),
        direction: ShiftDirection::Forward,
        target: ShiftTarget::Both,
        affect: ShiftAffect::Selected(&sel),
    };
    let _ = shift_times(&script, shift_opts);

    let sel_str = String::from_utf8_lossy(data);
    let needle = sel_str.lines().next().unwrap_or("").trim();
    let _ = select_lines(
        &script,
        &sel,
        SelectLinesOptions {
            pattern: needle,
            mode: MatchMode::Contains,
            field: SelectField::Text,
            case_sensitive: false,
            match_dialogue: true,
            match_comments: true,
            invert: false,
            action: SelectionAction::Set,
        },
    );

    let _ = join_lines(&script, &sel, &JoinMode::KeepFirst);
    let _ = join_lines(
        &script,
        &sel,
        &JoinMode::Concatenate {
            separator: " ".to_owned(),
        },
    );
    if count > 0 {
        let _ = split_line(&script, 0, SplitMode::ByHardNewline);
        let _ = split_line(&script, 0, SplitMode::AtCursor(4));
    }
    let _ = split_selected_by_karaoke(&script, &sel);
    let _ = timing_post_process(&script, TppOptions::default());

    let resample_opts = ResampleOptions {
        source_override: Some((1280, 720)),
        ar_mode: AspectRatioMode::AddBorders,
        ..ResampleOptions::new(1920, 1080)
    };
    let _ = resample_resolution(&script, &resample_opts);

    let _ = find_and_replace(
        &script,
        FindReplaceOptions {
            query: needle,
            replacement: "x",
            field: SearchField::Text,
            case_sensitive: false,
            use_regex: false,
            skip_tags: false,
            scope: SearchScope::All,
        },
    );

    let mut syls = parse_karaoke_syllables(&sel_str);
    let rebuilt = rebuild_karaoke_line(&syls);
    assert!(std::str::from_utf8(rebuilt.as_bytes()).is_ok());
    if !syls.is_empty() {
        let _ = split_syllable(&mut syls, 0, 1);
        if syls.len() >= 2 {
            let _ = merge_syllables(&mut syls, 0, 1);
        }
    }

    // Invariant: `shift_times` and `resample_resolution` preserve leading `{=id}` extradata and text.
    let mut inv = ScriptFile::new_default();
    let body: String = sel_str
        .chars()
        .take(128)
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect();
    let tagged_text = format!("{{=77}}{{\\pos(100,200)}}{body}");
    inv.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            tagged_text.clone(),
        ));
    if let Ok(cmd) = shift_times(
        &inv,
        ShiftOptions {
            amount: ShiftAmount::TimeCs(10),
            direction: ShiftDirection::Forward,
            target: ShiftTarget::Both,
            affect: ShiftAffect::All,
        },
    ) {
        let mut s2 = inv.clone();
        if cmd.apply(&mut s2).is_ok()
            && let Some(ev) = s2.events().next()
        {
            assert!(ev.text().starts_with("{=77}"));
            assert_eq!(ev.text(), tagged_text);
        }
    }
    if let Ok(cmd) = resample_resolution(&inv, &resample_opts) {
        let mut s2 = inv;
        if cmd.apply(&mut s2).is_ok()
            && let Some(ev) = s2.events().next()
        {
            assert!(ev.text().starts_with("{=77}"));
        }
    }
}
