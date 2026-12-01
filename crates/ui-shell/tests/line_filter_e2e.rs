//! End-to-end user-driven tests for Feature A: Grid Line Filter (`All` / `Dialogue` / `Karaoke`),
//! `line-class` classification rules 1-5, incremental reclassification, manual `[Script Info]`
//! overrides surviving save/load, localized status bar, and visible-only batch actions.

use ass_core::{AssEvent, AssTime, EventKind, ScriptFile, parse_ass, serialize_ass};
use i18n_catalog::Locale;
use std::path::Path;
use ui_grid::{LineClass, LineFilter, StyleClassOverride};
use ui_shell::AppShell;

fn ev(
    kind: EventKind,
    start_cs: u32,
    end_cs: u32,
    style: &str,
    effect: &str,
    text: &str,
) -> AssEvent {
    let mut e = AssEvent::dialogue(
        AssTime::from_cs(start_cs),
        AssTime::from_cs(end_cs),
        text.to_owned(),
    );
    e.set_kind(kind);
    e.set_style(style.to_owned());
    e.set_effect(effect.to_owned());
    e
}

fn build_sample_episode_script() -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    // 0: template line
    sec.push_event(ev(
        EventKind::Comment,
        0,
        0,
        "OP-Romaji",
        "template line",
        "!retime(\"syl\",0,0)!{\\fad(50,50)}",
    ));
    // 1: code line
    sec.push_event(ev(
        EventKind::Comment,
        0,
        0,
        "OP-Romaji",
        "code once",
        "color = '&H00FFFF&'",
    ));
    // 2: OP-Romaji \k line
    sec.push_event(ev(
        EventKind::Dialogue,
        1000,
        1400,
        "OP-Romaji",
        "karaoke",
        r"{\k30}Ka{\kf45}ze {\ko20}no {\kt10}u{\K25}ta",
    ));
    // 3: OP-Romaji generated fx line
    sec.push_event(ev(
        EventKind::Dialogue,
        1000,
        1400,
        "OP-Romaji",
        "fx",
        r"{\pos(640,100)}Kaze",
    ));
    // 4: OP-TL overlapping OP-Romaji -> KaraokeTranslation
    sec.push_event(ev(
        EventKind::Dialogue,
        1020,
        1380,
        "OP-TL",
        "",
        "Song of the wind (target)",
    ));
    // 5: Dialogue with raw tags that must remain untouched
    sec.push_event(ev(
        EventKind::Dialogue,
        2000,
        2500,
        "Default",
        "",
        r"{\fad(0,500)\an8\pos(970,845)}Hello world (target)",
    ));
    // 6: Sign line -> Dialogue
    sec.push_event(ev(
        EventKind::Dialogue,
        2600,
        3000,
        "Signs",
        "",
        r"{\pos(320,180)}Station Sign (target)",
    ));
    // 7: Translator note comment -> Dialogue
    sec.push_event(ev(
        EventKind::Comment,
        2600,
        3000,
        "Notes",
        "",
        "TL Note: check kanji (target)",
    ));
    // 8: ED Kanji with \k -> Karaoke
    sec.push_event(ev(
        EventKind::Dialogue,
        5000,
        5400,
        "ED Kanji",
        "",
        r"{\k40}星{\k50}空",
    ));
    // 9: ED Eng overlapping ED Kanji -> KaraokeTranslation
    sec.push_event(ev(
        EventKind::Dialogue,
        5020,
        5380,
        "ED Eng",
        "",
        "Starry sky (target)",
    ));
    // 10: Odd style name overlapping ED but no family match -> Dialogue
    sec.push_event(ev(
        EventKind::Dialogue,
        5020,
        5380,
        "CreditsBanner",
        "",
        "Directed by HLouis",
    ));
    script
}

#[test]
fn user_workflow_filter_status_bar_overrides_incremental_edit_and_visible_select_all() {
    let script = build_sample_episode_script();
    let mut shell = AppShell::new(script);

    // Default filter is All.
    assert_eq!(shell.grid.model.line_filter(), LineFilter::All);
    assert_eq!(shell.grid.model.visible_row_count(), 11);
    assert!(shell.filter_status_text().is_none());

    // Switch to Dialogue only via View command.
    shell.execute_command("view/filter/dialogue");
    assert_eq!(shell.grid.model.line_filter(), LineFilter::Dialogue);
    // Dialogue rows: 5 (Default), 6 (Signs), 7 (Notes), 10 (CreditsBanner)
    assert_eq!(shell.grid.model.visible_row_count(), 4);
    assert_eq!(shell.grid.model.logical_row_at_visible(0), Some(5));
    assert_eq!(shell.grid.model.logical_row_at_visible(3), Some(10));

    // Row filter NEVER strips raw override tags.
    let row5_text = shell
        .doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(5))
        .map_or("", AssEvent::text);
    assert_eq!(
        row5_text,
        r"{\fad(0,500)\an8\pos(970,845)}Hello world (target)"
    );

    // Status bar shows localized count in English and Vietnamese.
    assert_eq!(
        shell.filter_status_text(),
        Some("Filtering: Dialogue (4/11 lines)")
    );
    shell.set_locale(Locale::Vi);
    assert_eq!(
        shell.filter_status_text(),
        Some("Đang lọc: Lời thoại (4/11 dòng)")
    );
    shell.set_locale(Locale::En);

    // Select All while filtered selects ONLY visible Dialogue rows [5, 6, 7, 10].
    shell.execute_command("subtitle/select/all");
    assert_eq!(shell.grid.model.selected_indices(), vec![5, 6, 7, 10]);

    // Cycle shortcut switches Dialogue -> Karaoke.
    shell.execute_command("view/filter/cycle");
    assert_eq!(shell.grid.model.line_filter(), LineFilter::Karaoke);
    // Karaoke rows: 0, 1, 2, 3, 4, 8, 9 (7 lines)
    assert_eq!(shell.grid.model.visible_row_count(), 7);
    assert_eq!(
        shell.filter_status_text(),
        Some("Filtering: Karaoke (7/11 lines)")
    );

    // Select All under Karaoke selects ONLY Karaoke rows.
    shell.execute_command("subtitle/select/all");
    assert_eq!(
        shell.grid.model.selected_indices(),
        vec![0, 1, 2, 3, 4, 8, 9]
    );

    // Manual override via grid context menu ("This style is: Karaoke") on row 10 ("CreditsBanner").
    shell.set_style_class_override_for_row(10, StyleClassOverride::Karaoke);
    assert_eq!(shell.grid.model.line_class_of(10), Some(LineClass::Karaoke));
    assert_eq!(shell.grid.model.visible_row_count(), 8);

    // Save + reload round-trip preserves the manual override in [Script Info].
    let saved = serialize_ass(shell.doc.script());
    assert!(saved.contains("HLouis Line Class:"));
    let reloaded = parse_ass(&saved).value;
    let shell2 = AppShell::new(reloaded);
    assert_eq!(
        shell2.grid.model.line_class_of(10),
        Some(LineClass::Karaoke)
    );

    // Incremental edit on row 6 ("Signs") adding \k reclassifies row 6 to Karaoke immediately.
    let edited_sign = ev(
        EventKind::Dialogue,
        2600,
        3000,
        "Signs",
        "",
        r"{\k30}Station {\k30}Sign",
    );
    shell.grid.sync_row(6, &edited_sign);
    assert_eq!(shell.grid.model.line_class_of(6), Some(LineClass::Karaoke));
    assert_eq!(shell.grid.model.visible_row_count(), 9);

    // Per-file filter persistence in settings.
    let fake_path = Path::new("episode_01.ass");
    shell.settings.ui_state.recent_line_filter_for_sub.insert(
        fake_path.to_string_lossy().into_owned(),
        "karaoke".to_owned(),
    );
    shell.set_line_filter(LineFilter::All);
    assert_eq!(shell.grid.model.line_filter(), LineFilter::All);
    shell.restore_line_filter_for_path(fake_path);
    assert_eq!(shell.grid.model.line_filter(), LineFilter::Karaoke);
}
