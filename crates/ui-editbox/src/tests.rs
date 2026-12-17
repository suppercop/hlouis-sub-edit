use super::*;
use ass_core::ScriptFile;
use egui_kittest::Harness;
use i18n_catalog::Locale;
use syntax_highlight::tokenize;
use theme::ThemeSpec;

#[test]
fn edit_box_renders_with_kittest_and_amends_document() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(250),
            r"{\an5\blur2}Hello\Nworld",
        ),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;

    let builder = Harness::builder().with_accessibility_check(false);
    let mut harness = builder.build_ui(move |ui| {
        if !inited {
            ui.ctx().set_fonts(fonts.clone());
            inited = true;
        }
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    harness.run();
}

/// Regression: the edit box (text layouter and the four "AB" colour buttons) must never
/// paint galleys cached across a font-atlas rebuild.
#[test]
fn edit_box_galleys_are_fresh_after_atlas_rebuild() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(250), r"{\an5}Hello\Nworld"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let frame = |ctx: &egui::Context, doc: &mut DocumentController, state: &mut EditBoxState| {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_edit_box(ui, doc, state, None, &pal, &cat);
        });
        out.textures_delta.clear();
        let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
        assert!(
            galleys.iter().any(|g| g.job.text == "AB"),
            "AB buttons must be painted"
        );
        ui_theme::galley_check::count_stale(ctx, &out.shapes)
    };
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    let _ = doc.amend_text(0, "test", "Tiếng Việt ắặẳẵ ứừửữự 日本語の字幕");
    state.sync_active_line(&doc, None);
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    ctx.set_pixels_per_point(1.5);
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    // Rebuilt fonts (new atlas) invalidate every galley, including the cached AB buttons.
    ctx.set_fonts(egui::FontDefinitions::default());
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
    assert_eq!(frame(&ctx, &mut doc, &mut state), 0);
}

#[test]
fn edit_box_renders_with_default_fonts_and_reuses_cached_event() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(250),
            r"{\an5\blur2}Cached\Nevent",
        ),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let lookups = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let lookups_c = lookups.clone();

    let mut harness = Harness::builder()
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
            lookups_c.set(state.event_lookups());
        });
    for _ in 0..5 {
        harness.step();
    }
    assert_eq!(
        lookups.get(),
        1,
        "edit-box active event should be looked up once across 5 unchanged frames"
    );
}

#[test]
fn edit_box_event_cache_refreshes_on_amend_undo_and_line_change_only() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Original 0"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Original 1"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();

    // Initial load fetches event 0 once.
    state.sync_active_line(&doc, None);
    assert_eq!(state.text_buf, "Original 0");
    assert_eq!(state.event_cache_refreshes(), 1);
    assert_eq!(state.event_lookups(), 1);

    // Idle frames must not refresh or call get_event.
    for _ in 0..5 {
        state.sync_active_line(&doc, None);
    }
    assert_eq!(state.event_cache_refreshes(), 1);
    assert_eq!(state.event_lookups(), 1);

    // Same-line amend_text refreshes text_buf in O(1) without calling get_event.
    doc.amend_text(0, "typing", "Amended 0").expect("amend");
    state.sync_active_line(&doc, None);
    assert_eq!(state.text_buf, "Amended 0");
    assert_eq!(state.event_cache_refreshes(), 2);
    assert_eq!(state.event_lookups(), 1);

    // Undo refreshes cached event and restores original text.
    doc.undo().expect("undo");
    state.sync_active_line(&doc, None);
    assert_eq!(state.text_buf, "Original 0");
    assert_eq!(state.event_cache_refreshes(), 3);
    assert_eq!(state.event_lookups(), 2);

    // Active-line change refreshes cached event for line 1.
    doc.set_selection(Some(1), &[1]);
    state.sync_active_line(&doc, None);
    assert_eq!(state.text_buf, "Original 1");
    assert_eq!(state.event_cache_refreshes(), 4);
    assert_eq!(state.event_lookups(), 3);

    // Subsequent idle frames stay cached.
    state.sync_active_line(&doc, None);
    assert_eq!(state.event_cache_refreshes(), 4);
    assert_eq!(state.event_lookups(), 3);
}

#[test]
fn parse_ass_colour_and_sync_active_style_swatches() {
    assert_eq!(
        parse_ass_colour_rgb("&H00FFE080"),
        Some(Color32::from_rgb(0x80, 0xE0, 0xFF))
    );
    assert_eq!(
        parse_ass_colour_rgb("&H000000FF&"),
        Some(Color32::from_rgb(0xFF, 0x00, 0x00))
    );
    let raw = "[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Sign,Arial,42,&H00FFE080,&H000000FF,&H00102030,&H00000000,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Sign,,0,0,0,,Test
";
    let doc = DocumentController::new(ass_core::parse_ass(raw).value);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    assert_eq!(
        state.colour_swatches[0],
        Color32::from_rgb(0x80, 0xE0, 0xFF)
    );
    assert_eq!(
        state.colour_swatches[1],
        Color32::from_rgb(0xFF, 0x00, 0x00)
    );
    assert_eq!(
        state.colour_swatches[2],
        Color32::from_rgb(0x30, 0x20, 0x10)
    );
    assert_eq!(
        state.colour_swatches[3],
        Color32::from_rgb(0x00, 0x00, 0x00)
    );
}

#[test]
fn manual_time_duration_frame_mode_and_invalid_revert() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Line 0"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    let ev0 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0")
        .clone();

    // 1. Typed Start time updates event and is undoable.
    "0:00:01.50".clone_into(&mut state.start_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev0,
        TimeFieldKind::Start,
        None
    ));
    let ev1 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev1")
        .clone();
    assert_eq!(ev1.start().as_cs(), 150);
    assert_eq!(ev1.end().as_cs(), 300);
    // cached_event is refreshed after commit_time_field succeeds.
    assert_eq!(
        state.cached_event.as_ref().map(AssEvent::start),
        Some(AssTime::from_cs(150))
    );

    // 2. Typed Duration recomputes End.
    "0:00:02.50".clone_into(&mut state.dur_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev1,
        TimeFieldKind::Duration,
        None
    ));
    let ev2 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev2")
        .clone();
    assert_eq!(ev2.start().as_cs(), 150);
    assert_eq!(ev2.end().as_cs(), 400);

    // Undo restores previous end.
    let _ = doc.undo().expect("undo");
    let ev_undo = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev_undo")
        .clone();
    assert_eq!(ev_undo.end().as_cs(), 300);

    // 3. Invalid input reverts without mutating document.
    "not-a-time".clone_into(&mut state.start_buf);
    assert!(!commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev_undo,
        TimeFieldKind::Start,
        None
    ));
    assert_eq!(state.start_buf, "0:00:01.50");
}

#[test]
fn manual_frame_mode_with_and_without_video() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(150), AssTime::from_cs(300), "Line 0"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    let ev_undo = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev_undo")
        .clone();

    // 4. Frame mode with video timecodes (24000/1001).
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    state.frame_mode = true;
    "48".clone_into(&mut state.start_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev_undo,
        TimeFieldKind::Start,
        Some(&tc)
    ));
    let ev_f = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev_f")
        .clone();
    assert_eq!(
        ev_f.start().as_cs(),
        tc.frame_to_time_cs(48, TimeType::Start)
    );

    // 5. Frame mode without video uses default fallback fps.
    "96".clone_into(&mut state.end_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev_f,
        TimeFieldKind::End,
        None
    ));
    let ev_fb = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev_fb")
        .clone();
    let fb = default_fallback_timecodes();
    assert_eq!(ev_fb.end().as_cs(), fb.frame_to_time_cs(96, TimeType::End));
}

#[test]
fn effective_biu_flags_handles_mid_utf8_and_bare_reset_and_multiline_time_commit() {
    let script = ass_core::parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 1\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line 2\n",
    )
    .value;
    // Must not panic on any byte offset inside Vietnamese override text, and bare `\b` resets.
    let vi = r"{\fnTiếng Việt\b1}foo{\b}bar";
    for b in 0..=vi.len() {
        let _ = effective_biu_flags_at(vi, "Default", &script, b);
    }
    assert!(!effective_biu_flags_at(vi, "Default", &script, vi.len())[0]);

    // Multi-line commit_time_field updates all selected lines in one undo step.
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0, 1]);
    let ev0 = doc.script().events().next().expect("ev0").clone();
    let mut state = EditBoxState::default();
    "0:00:05.00".clone_into(&mut state.end_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev0,
        TimeFieldKind::End,
        None
    ));
    let evs: Vec<&AssEvent> = doc.script().events().collect();
    assert_eq!(evs[0].end().as_cs(), 500);
    assert_eq!(evs[1].end().as_cs(), 500);
    assert!(doc.undo().expect("undo").is_some());
    let evs_u: Vec<&AssEvent> = doc.script().events().collect();
    assert_eq!(evs_u[1].end().as_cs(), 400);
}

#[test]
fn non_char_boundary_spell_span_never_duplicates_text() {
    let text = "Xin chào thế giới";
    let spans = tokenize(text);
    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::proportional(13.0);
    // Byte 6 is inside multi-byte 'à' (bytes 5..7).
    let bad_errors = vec![
        SpellErrorInfo {
            start: 4,
            end: 6,
            word: "chà".to_owned(),
            suggestions: vec![],
            soft: false,
        },
        SpellErrorInfo {
            start: 6,
            end: text.len(),
            word: "o".to_owned(),
            suggestions: vec![],
            soft: true,
        },
    ];
    let job =
        build_highlighted_layout_job_with_spell(text, &spans, &bad_errors, &pal, &font, 400.0);
    assert_eq!(job.text, text);
    // Verify sections cover 0..text.len() contiguously with zero overlap or duplication.
    let mut pos = 0usize;
    for sec in &job.sections {
        let s: usize = sec.byte_range.start.into();
        let e: usize = sec.byte_range.end.into();
        assert_eq!(s, pos);
        assert!(e > s);
        assert!(text.is_char_boundary(s));
        assert!(text.is_char_boundary(e));
        pos = e;
    }
    assert_eq!(pos, text.len());
}

#[test]
fn overlapping_token_spans_never_produce_non_monotonic_layout_sections() {
    let text = "Hello world";
    let overlapping = vec![
        TokenSpan {
            start: 0,
            end: 7,
            kind: TokenKind::PlainText,
            drawing_after: false,
        },
        TokenSpan {
            start: 3,
            end: 11,
            kind: TokenKind::TagName,
            drawing_after: false,
        },
    ];
    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::monospace(13.0);

    for errors in [
        vec![],
        vec![SpellErrorInfo {
            start: 0,
            end: 5,
            word: "Hello".to_owned(),
            suggestions: vec![],
            soft: false,
        }],
    ] {
        let job = build_highlighted_layout_job_with_spell(
            text,
            &overlapping,
            &errors,
            &pal,
            &font,
            400.0,
        );
        let mut pos = 0usize;
        for sec in &job.sections {
            let s: usize = sec.byte_range.start.into();
            let e: usize = sec.byte_range.end.into();
            assert_eq!(s, pos, "non-monotonic section start {s} != {pos}");
            assert!(e > s);
            pos = e;
        }
        assert_eq!(pos, text.len());
    }
}

#[test]
fn layout_job_merges_adjacent_identical_sections_and_uses_palette_escape() {
    let mut pal = theme::palette(ThemeSpec::Dark);
    pal.syntax_escape = theme::Rgba8::rgb(11, 22, 33);
    assert_eq!(
        token_color(TokenKind::Escape, &pal),
        Color32::from_rgb(11, 22, 33)
    );

    let text = r"Hello\Nworld";
    let spans = tokenize(text);
    let font = FontId::monospace(14.0);
    // Make Escape have the same colour as PlainText to verify adjacent section merging.
    pal.syntax_escape = pal.syntax_plain;
    let job = build_highlighted_layout_job(text, &spans, &pal, &font, 400.0);
    assert_eq!(job.sections.len(), 1);
    assert_eq!(
        job.sections[0].byte_range,
        ByteIndex(0)..ByteIndex(text.len())
    );
}

#[test]
fn active_spell_errors_gates_stale_spell_key() {
    let mut state = EditBoxState::default();
    "hello wrld".clone_into(&mut state.text_buf);
    state.spell_errors = vec![SpellErrorInfo {
        start: 6,
        end: 10,
        word: "wrld".to_owned(),
        suggestions: vec!["world".to_owned()],
        soft: false,
    }];
    state.spell_errors_key = Some((0, spell_text_hash("hello wrld")));
    assert_eq!(
        active_spell_errors(
            state.spellcheck_enabled,
            &state.spell_errors,
            state.spell_errors_key,
            0,
            spell_text_hash(&state.text_buf),
        )
        .len(),
        1
    );
    // Wrong line index -> gated off.
    assert_eq!(
        active_spell_errors(
            state.spellcheck_enabled,
            &state.spell_errors,
            state.spell_errors_key,
            1,
            spell_text_hash(&state.text_buf),
        ),
        []
    );
    // Edited text -> hash mismatch -> gated off.
    "hello world!".clone_into(&mut state.text_buf);
    assert_eq!(
        active_spell_errors(
            state.spellcheck_enabled,
            &state.spell_errors,
            state.spell_errors_key,
            0,
            spell_text_hash(&state.text_buf),
        ),
        []
    );
}

#[test]
fn normalize_newlines_shifts_cursor_per_replaced_newline() {
    // Single Enter at char 5 ("Hello\nWorld", cursor at 6 -> "Hello\NWorld", cursor at 7).
    let (norm, p, s) = normalize_newlines_and_shift_cursors("Hello\nWorld", 6, 6);
    assert_eq!(norm, r"Hello\NWorld");
    assert_eq!((p, s), (7, 7));

    // Multiline paste with two `\n` before cursor.
    let (norm2, p2, s2) = normalize_newlines_and_shift_cursors("a\nb\nc", 5, 5);
    assert_eq!(norm2, r"a\Nb\Nc");
    assert_eq!((p2, s2), (7, 7));

    // CRLF (`\r\n`, 2 chars -> `\N`, 2 chars) keeps cursor delta 0.
    let (norm3, p3, s3) = normalize_newlines_and_shift_cursors("a\r\nb", 4, 4);
    assert_eq!(norm3, r"a\Nb");
    assert_eq!((p3, s3), (4, 4));
}

#[test]
fn apply_time_overwrite_rejects_non_ascii_and_invalid_tens_digits() {
    // Non-ASCII multi-byte character rejected without corrupting 10-char mask.
    let mut buf = "0:00:ệ20.90".to_owned();
    let next = apply_time_overwrite_edit("0:00:20.90", &mut buf);
    assert_eq!(buf, "0:00:20.90");
    assert_eq!(next, Some(5));

    // Tens-of-minutes > '5' (slot 2) rejected cleanly.
    let mut buf_m = "0:600:20.90".to_owned();
    let next_m = apply_time_overwrite_edit("0:00:20.90", &mut buf_m);
    assert_eq!(buf_m, "0:00:20.90");
    assert_eq!(next_m, Some(2));

    // Tens-of-seconds > '5' (slot 5) rejected cleanly.
    let mut buf_s = "0:00:920.90".to_owned();
    let next_s = apply_time_overwrite_edit("0:00:20.90", &mut buf_s);
    assert_eq!(buf_s, "0:00:20.90");
    assert_eq!(next_s, Some(5));

    // Tens-of-seconds == '5' is valid.
    let mut buf_ok = "0:00:520.90".to_owned();
    let next_ok = apply_time_overwrite_edit("0:00:20.90", &mut buf_ok);
    assert_eq!(buf_ok, "0:00:50.90");
    assert_eq!(next_ok, Some(6));
}

#[test]
fn count_visible_chars_counts_literal_backslashes() {
    assert_eq!(count_visible_chars_and_cps(r"a\b", 100), (3, 3));
    assert_eq!(count_visible_chars_and_cps(r"a\", 100), (2, 2));
    assert_eq!(count_visible_chars_and_cps(r"a\\b", 100), (4, 4));
    assert_eq!(count_visible_chars_and_cps(r"a\Nb", 100), (1, 2));
    assert_eq!(count_visible_chars_and_cps(r"a\hb", 100), (3, 2));
    assert_eq!(count_visible_chars_and_cps(r"a\{\b1}b", 100), (3, 3));
}

#[test]
fn original_snapshot_and_cursor_preserved_across_non_text_edits_and_focus_loss() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Initial text"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Second line"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    assert_eq!(state.original_snapshot, "Initial text");

    // Edit text, flush, then perform a non-text edit (layer change) on the same line.
    doc.amend_text(0, "typing", "Edited text").expect("amend");
    doc.flush_amend().expect("flush");
    commit_field_for_selection(&mut doc, 0, "layer", |ev| ev.set_layer(2));
    state.set_cursor_char_index(Some(4));
    state.sync_active_line(&doc, None);
    // original_snapshot must NOT be clobbered by the non-text edit!
    assert_eq!(state.original_snapshot, "Initial text");
    // cursor_char_index must be preserved while active_line stays 0.
    assert_eq!(state.cursor_char_index(), Some(4));

    // Rendering unfocused preserves cursor_char_index for menu-triggered "Split at cursor".
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out.textures_delta.clear();
    assert_eq!(state.cursor_char_index(), Some(4));

    // Switching active line resets cursor_char_index and updates original_snapshot.
    doc.set_selection(Some(1), &[1]);
    state.sync_active_line(&doc, None);
    assert_eq!(state.cursor_char_index(), None);
    assert_eq!(state.original_snapshot, "Second line");
}

#[test]
fn multiline_frame_mode_duration_computes_per_target_end_frame() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(tc.frame_to_time_cs(10, TimeType::Start)),
            AssTime::from_cs(tc.frame_to_time_cs(20, TimeType::End)),
            "L0",
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(tc.frame_to_time_cs(100, TimeType::Start)),
            AssTime::from_cs(tc.frame_to_time_cs(110, TimeType::End)),
            "L1",
        ),
    );
    let mut doc = DocumentController::new(script);
    // Unsorted + duplicate selection to also verify sort & dedup.
    doc.set_selection(Some(0), &[1, 0, 1]);
    let mut state = EditBoxState {
        frame_mode: true,
        ..EditBoxState::default()
    };
    state.sync_active_line(&doc, Some(&tc));
    let ev0 = state.cached_event.clone().expect("ev0");
    "24".clone_into(&mut state.dur_buf);
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &ev0,
        TimeFieldKind::Duration,
        Some(&tc)
    ));
    let evs: Vec<&AssEvent> = doc.script().events().collect();
    assert_eq!(
        evs[0].end().as_cs(),
        tc.frame_to_time_cs(10 + 24 - 1, TimeType::End)
    );
    assert_eq!(
        evs[1].end().as_cs(),
        tc.frame_to_time_cs(100 + 24 - 1, TimeType::End)
    );
    assert_eq!(state.dur_buf, "24");
}

#[test]
fn shift_enter_and_ctrl_enter_parity() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "HelloWorld"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "NextLine"),
    );
    let mut doc = DocumentController::new(script);
    let mut state = EditBoxState {
        shift_enter_mode: ShiftEnterMode::InsertSoftNewline,
        request_focus: true,
        ..EditBoxState::default()
    };
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();

    // Frame 1: focus the edit box.
    let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out1.textures_delta.clear();
    state.last_sel_start_byte = 5;
    state.last_sel_end_byte = 5;
    state.last_cursor_byte = 5;

    // Frame 2: Shift+Enter in InsertSoftNewline mode inserts `\n`.
    let mut input = egui::RawInput::default();
    input.events.push(egui::Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    });
    let mut out2 = ctx.run_ui(input, |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out2.textures_delta.clear();
    assert_eq!(state.text_buf, r"Hello\nWorld");

    // Frame 3: Ctrl+Enter commits in place via flush_amend (creates undo entry).
    let undo_before = doc.undo_len();
    let mut input_ctrl = egui::RawInput::default();
    input_ctrl.events.push(egui::Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::CTRL,
    });
    let mut out3 = ctx.run_ui(input_ctrl, |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out3.textures_delta.clear();
    assert_eq!(doc.undo_len(), undo_before + 1);
    assert_eq!(doc.active_line(), Some(0));

    // Frame 4: Shift+Enter in CommitAndNextLine mode advances to line 1.
    state.shift_enter_mode = ShiftEnterMode::CommitAndNextLine;
    let mut input_adv = egui::RawInput::default();
    input_adv.events.push(egui::Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    });
    let mut out4 = ctx.run_ui(input_adv, |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out4.textures_delta.clear();
    assert_eq!(doc.active_line(), Some(1));
}

#[test]
fn effective_biu_flags_does_not_panic_on_non_ascii_tag_start() {
    let script = ScriptFile::new_default();
    // Multi-byte UTF-8 character immediately after `\` must not panic on byte slice `ts + 1`.
    let s = r"{\ệ\b1}hello";
    for b in 0..=s.len() {
        let _ = effective_biu_flags_at(s, "Default", &script, b);
    }
    assert!(effective_biu_flags_at(s, "Default", &script, s.len())[0]);
    // Bare `{\ệ}` without subsequent tags must also be safe.
    let bare = r"{\ệ}";
    for b in 0..=bare.len() {
        assert_eq!(
            effective_biu_flags_at(bare, "Default", &script, b),
            [false; 4]
        );
    }
}

#[test]
fn accesskit_tree_exposes_editbox_text_and_controls() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 250),
            format!(r"{{\i1}}Editable subtitle line #{i}"),
        );
        ev.set_name(format!("Actor{i}"));
        ev.set_effect("fx".to_owned());
        sec.insert_event(i as usize, ev);
    }
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(5), &[5]);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(1024.0, 260.0),
            )),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
            });
        },
    );
    out.textures_delta.clear();

    let update = out
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update must be emitted when enabled");

    let text_node = update
        .nodes
        .iter()
        .find(|(_, n)| {
            n.role() == egui::accesskit::Role::MultilineTextInput
                && n.label() == Some("Subtitle Text")
        })
        .map(|(_, n)| n)
        .expect("expected MultilineTextInput labelled 'Subtitle Text'");
    assert_eq!(
        text_node.value(),
        Some(r"{\i1}Editable subtitle line #5"),
        "Subtitle Text node must expose current editable value"
    );

    let labels: Vec<&str> = update.nodes.iter().filter_map(|(_, n)| n.label()).collect();
    for expected in [
        "Start",
        "End",
        "Duration",
        "Style",
        "Actor",
        "Effect",
        "Layer",
        "Left margin",
        "Right margin",
        "Vertical margin",
        "Bold",
        "Italic",
        "Underline",
        "Strikeout",
        "Font",
        "Primary colour (\\1c)",
        "Secondary colour (\\2c)",
        "Outline colour (\\3c)",
        "Shadow colour (\\4c)",
    ] {
        assert!(
            labels.contains(&expected),
            "missing AccessKit control label {expected:?} in {labels:?}"
        );
    }
}

#[test]
fn edit_box_no_longer_renders_auto_save_checkbox() {
    use egui_kittest::kittest::Queryable;

    let script = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        "Line 1".to_owned(),
    );
    let mut doc_script = ScriptFile::new_default();
    doc_script.ensure_events_section_mut().push_event(script);
    let mut doc = DocumentController::new(doc_script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());

    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(egui::Vec2::new(720.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
        });
    harness.run();
    assert!(
        harness.query_by_label("Auto Save").is_none(),
        "Auto Save toggle must live in the File menu, not the Subtitle Edit Box"
    );
    assert!(harness.query_by_label("Show Original").is_some());
}

#[test]
fn edit_box_localizes_all_control_labels_and_tooltips_in_vi() {
    let script_ev = AssEvent::dialogue(
        AssTime::from_cs(0),
        AssTime::from_cs(200),
        "Xin chào".to_owned(),
    );
    let mut doc_script = ScriptFile::new_default();
    doc_script.ensure_events_section_mut().push_event(script_ev);
    let mut doc = DocumentController::new(doc_script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    state.set_locale(Locale::Vi);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::Vi);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();

    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(1024.0, 260.0),
            )),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
            });
        },
    );
    out.textures_delta.clear();
    let update = out
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update expected");
    let labels: Vec<&str> = update.nodes.iter().filter_map(|(_, n)| n.label()).collect();
    for expected in [
        "Bắt đầu",
        "Kết thúc",
        "Thời lượng",
        "Lớp",
        "Tăng lớp",
        "Giảm lớp",
        "Lề trái",
        "Lề phải",
        "Lề dọc",
        "Xác nhận thay đổi",
        "Độ dài dòng tối đa",
    ] {
        assert!(
            labels.contains(&expected),
            "missing Vietnamese AccessKit label {expected:?} in {labels:?}"
        );
    }
}

#[test]
fn uncommitted_time_field_commits_on_grid_row_switch_and_rnd_keeps_biu_flags() {
    // E-08: VSFilterMod `\rnd*` must not reset active bold/italic flags.
    let script_rnd = ass_core::parse_ass(
        "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,48,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Line 0\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,Line 1\n",
    )
    .value;
    let line = r"{\b1\rnd10}hello";
    assert!(
        effective_biu_flags_at(line, "Default", &script_rnd, line.len())[0],
        "\\rnd10 must not reset \\b1"
    );

    // E-04: Typing into Start buffer without Enter/Tab commits row 0 when selection switches to row 1.
    let mut doc = DocumentController::new(script_rnd);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out.textures_delta.clear();

    "0:00:01.50".clone_into(&mut state.start_buf);
    doc.set_selection(Some(1), &[1]);
    let mut changed_on_switch = false;
    let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
        changed_on_switch = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
    });
    out2.textures_delta.clear();
    assert!(changed_on_switch);
    assert_eq!(state.pending_dirty_time_commit_idx, Some(0));
    let evs: Vec<&AssEvent> = doc.script().events().collect();
    assert_eq!(evs[0].start().as_cs(), 150);
    assert_eq!(evs[1].start().as_cs(), 300);

    // E-07 + E-15: Shift+Enter CommitAndAdvance honors host next_visible_row_hint, skipping hidden rows.
    let mut doc2 = DocumentController::new(ass_core::parse_ass(
        "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,R0\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,R1 hidden\nDialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,R2 hidden\nDialogue: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,R3 visible\n",
    ).value);
    doc2.set_selection(Some(0), &[0]);
    let mut st2 = EditBoxState {
        shift_enter_mode: ShiftEnterMode::CommitAndNextLine,
        use_visible_row_hint: true,
        next_visible_row_hint: Some(3),
        request_focus: true,
        ..EditBoxState::default()
    };
    let mut o1 = ctx.run_ui(egui::RawInput::default(), |ui| {
        let _ = show_edit_box(ui, &mut doc2, &mut st2, None, &pal, &cat);
    });
    o1.textures_delta.clear();
    st2.next_visible_row_hint = Some(3);
    let mut o2 = ctx.run_ui(
        egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::SHIFT,
            }],
            ..Default::default()
        },
        |ui| {
            let _ = show_edit_box(ui, &mut doc2, &mut st2, None, &pal, &cat);
        },
    );
    o2.textures_delta.clear();
    assert_eq!(doc2.active_line(), Some(3));
    assert!(st2.commit_advance_requested);
    assert_eq!(st2.last_edit_kind, EditBoxChangeKind::FullOrMultiRow);
}

#[test]
fn right_click_hit_test_targets_clicked_word_only_and_offers_add_to_dict() {
    use egui_kittest::kittest::Queryable as _;

    let mut doc_script = ScriptFile::new_default();
    doc_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "wrld validword".to_owned(),
        ));
    let mut doc = DocumentController::new(doc_script);
    doc.set_selection(Some(0), &[0]);
    let state = EditBoxState {
        spell_errors: vec![SpellErrorInfo {
            start: 0,
            end: 4,
            word: "wrld".to_owned(),
            suggestions: vec!["world".to_owned()],
            soft: false,
        }],
        spell_errors_key: Some((0, spell_text_hash("wrld validword"))),
        ..Default::default()
    };

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let doc_cell = std::rc::Rc::new(std::cell::RefCell::new((doc, state)));
    let cell_ui = std::rc::Rc::clone(&doc_cell);
    let mut h = Harness::builder()
        .with_size(egui::Vec2::new(640.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut g = cell_ui.borrow_mut();
            let (ref mut d, ref mut st) = *g;
            let _ = show_edit_box(ui, d, st, None, &pal, &cat);
        });
    h.run();

    // Right-click strictly over valid text ("validword") -> must NOT surface "wrld" typo
    // menu from `ctx_spell.first()`.
    let edit_rect = h
        .get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Subtitle Text")
        .rect();
    let valid_pos = Pos2::new(
        (edit_rect.left() + 180.0).min(edit_rect.right() - 8.0),
        edit_rect.top() + 8.0,
    );
    h.input_mut().events.extend([
        egui::Event::PointerMoved(valid_pos),
        egui::Event::PointerButton {
            pos: valid_pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: valid_pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run();
    assert!(
        h.query_by_label_contains("wrld").is_none(),
        "right-clicking valid word must not show typo header/menu for another word"
    );
    assert!(h.query_by_label("Copy").is_some());

    // Dismiss the first context menu popup before opening the second at "wrld".
    h.key_press(egui::Key::Escape);
    h.run();

    // Now right-click directly over byte 0..4 ("wrld") -> shows suggestion + Add to dictionary.
    let err_pos = Pos2::new(edit_rect.left() + 8.0, edit_rect.top() + 8.0);
    h.input_mut().events.extend([
        egui::Event::PointerMoved(err_pos),
        egui::Event::PointerButton {
            pos: err_pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: err_pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run();
    assert!(h.query_by_label("world").is_some());
    h.get_by_label_contains("Add").click();
    h.run();
    assert_eq!(
        doc_cell.borrow().1.pending_spell_action,
        Some(SpellContextAction::AddToDictionary("wrld".to_owned()))
    );
}

#[test]
fn colour_swatch_uses_script_styles_to_disambiguate_rnd_style_reset() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;

    let script = ass_core::parse_ass(
        "[V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\nStyle: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\nStyle: nd2,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1\n\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:00.00,0:00:05.00,Default,,0,0,0,,{\\1c&H112233&\\rnd2}Hi\n",
    )
    .value;
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    state.colour_swatches[0] = Color32::from_rgb(0x44, 0x55, 0x66);

    let cell = RefCell::new((doc, state));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(720.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(|ui| {
            let mut g = cell.borrow_mut();
            let (d, st) = &mut *g;
            let _ = show_edit_box(ui, d, st, None, &pal, &cat);
        });
    h.run();
    {
        let mut g = cell.borrow_mut();
        let caret = r"{\1c&H112233&\rnd2}".len() - 1;
        g.1.colour_swatches[0] = Color32::from_rgb(0x44, 0x55, 0x66);
        g.1.color_picker_override = Some(Color32::from_rgb(0x44, 0x55, 0x66));
        g.1.last_cursor_byte = caret;
        g.1.last_sel_start_byte = caret;
        g.1.last_sel_end_byte = caret;
    }
    h.get_by_label("Primary colour (\\1c)").click();
    h.run();

    let updated = cell
        .borrow()
        .0
        .effective_event_text(0)
        .expect("ev")
        .to_owned();
    assert!(
        updated == r"{\1c&H112233&\rnd2\1c&H665544&}Hi"
            || updated == r"{\1c&H112233&\rnd2\c&H665544&}Hi",
        "style named 'nd2' must preserve \\1c before \\rnd2 reset and emit new colour after \\rnd2: {updated}"
    );
}

#[test]
fn same_frame_row1_edit_and_time_focus_loss_preserves_row1_edit() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "0123456789abcdefghij",
        ),
    );
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    let stale_snapshot = state.cached_event.clone().expect("cached event");

    // Simulate a Row 1 edit committed earlier in the same frame before time focus loss.
    commit_field_for_selection(&mut doc, 0, "toggle comment", |ev| {
        ev.set_kind(EventKind::Comment);
        ev.set_name("Narrator");
    });

    // Time field commits using stale_snapshot; must re-read live event from doc so Comment/Actor survive.
    state.start_buf = "0:00:02.00".to_owned();
    assert!(commit_time_field(
        &mut doc,
        &mut state,
        0,
        &stale_snapshot,
        TimeFieldKind::Start,
        None,
    ));

    let live = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("live event");
    assert_eq!(live.kind(), EventKind::Comment);
    assert_eq!(live.name(), "Narrator");
    assert_eq!(live.start(), AssTime::from_cs(200));
}

#[test]
fn multiline_layouter_ignores_stale_spell_errors_when_text_differs() {
    use std::cell::RefCell;

    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "wrld valid"),
    );
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let state = EditBoxState {
        spell_errors: vec![SpellErrorInfo {
            start: 0,
            end: 4,
            word: "wrld".to_owned(),
            suggestions: vec!["world".to_owned()],
            soft: false,
        }],
        spell_errors_key: Some((0, spell_text_hash("wrld valid"))),
        ..Default::default()
    };

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let cell = RefCell::new((doc, state));
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Rect::from_min_size(Pos2::ZERO, Vec2::new(640.0, 260.0));
    let run_frame = |events: Vec<egui::Event>| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                let mut g = cell.borrow_mut();
                let (d, st) = &mut *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        let mut stack: Vec<&egui::Shape> = out.shapes.iter().map(|c| &c.shape).collect();
        while let Some(s) = stack.pop() {
            match s {
                egui::Shape::Text(t)
                    if t.galley.text().contains("wrld")
                        && t.galley
                            .job
                            .sections
                            .iter()
                            .any(|sec| sec.format.underline != egui::Stroke::NONE) =>
                {
                    return true;
                }
                egui::Shape::Vec(v) => stack.extend(v.iter()),
                _ => {}
            }
        }
        false
    };

    assert!(run_frame(Vec::new()), "initial text must paint underline");
    let pos = Pos2::new(60.0, 160.0);
    // Frame 2: click to focus TextEdit.
    let _ = run_frame(vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    // Frame 3: type while stale spell_errors_key still reflects "wrld valid".
    let has_underline_after_edit = run_frame(vec![egui::Event::Text("x".to_owned())]);
    let txt_after = cell.borrow().1.text_buf.clone();
    assert_ne!(txt_after, "wrld valid", "TextEdit must receive edit");
    assert!(
        !has_underline_after_edit,
        "edited buffer {txt_after:?} must NOT apply stale spell underline offsets"
    );
}

#[test]
fn sync_active_line_resets_byte_offsets_on_line_switch() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "0123456789abcdefghij",
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Hi"),
    );
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    state.sync_active_line(&doc, None);
    state.last_cursor_byte = 18;
    state.last_sel_start_byte = 10;
    state.last_sel_end_byte = 18;

    doc.set_selection(Some(1), &[1]);
    state.sync_active_line(&doc, None);
    assert_eq!(state.last_cursor_byte, 0);
    assert_eq!(state.last_sel_start_byte, 0);
    assert_eq!(state.last_sel_end_byte, 0);

    state.last_cursor_byte = 5;
    doc.set_selection(None, &[]);
    state.sync_active_line(&doc, None);
    assert_eq!(state.last_cursor_byte, 0);
    assert_eq!(state.last_sel_start_byte, 0);
    assert_eq!(state.last_sel_end_byte, 0);
}

#[test]
fn build_highlighted_layout_job_with_spell_parity_and_utf8_edge_cases() {
    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::proportional(14.0);
    let tok = |start, end, kind| TokenSpan {
        start,
        end,
        kind,
        drawing_after: false,
    };
    let err = |start, end, soft| SpellErrorInfo {
        start,
        end,
        word: String::new(),
        suggestions: Vec::new(),
        soft,
    };
    let cases = [
        ("", vec![], vec![]),
        (
            r"{\b1}wrld and teh end",
            vec![
                tok(0, 1, TokenKind::OverrideBrace),
                tok(1, 3, TokenKind::TagName),
                tok(3, 4, TokenKind::TagValue),
                tok(4, 5, TokenKind::OverrideBrace),
            ],
            vec![
                err(5, 9, false),
                err(7, 12, true),
                err(14, 17, false),
                err(100, 200, false),
            ],
        ),
        (
            "Xin chào thế giới {\\i1}áé",
            vec![tok(6, 7, TokenKind::TagName)], // invalid mid-UTF8 inside 'à'
            vec![err(6, 7, false), err(4, 9, true)],
        ),
    ];

    for (text, spans, errs) in cases {
        let job = build_highlighted_layout_job_with_spell(text, &spans, &errs, &pal, &font, 400.0);
        assert_eq!(job.text, text);
        let mut prev_end = 0;
        for sec in &job.sections {
            let s = sec.byte_range.start.0;
            let e = sec.byte_range.end.0;
            assert!(s < e && e <= text.len(), "bad section range {s}..{e}");
            assert!(s >= prev_end, "overlapping section {s} < {prev_end}");
            assert!(text.is_char_boundary(s) && text.is_char_boundary(e));
            prev_end = e;
        }
        assert_eq!(
            prev_end,
            text.len(),
            "sections dropped tail bytes ({prev_end} != {}) for {text:?}",
            text.len()
        );
        for w in job.sections.windows(2) {
            assert!(
                !(w[0].byte_range.end == w[1].byte_range.start
                    && w[0].format.color == w[1].format.color
                    && w[0].format.underline == w[1].format.underline),
                "adjacent identical sections must be merged"
            );
        }
    }
}

#[test]
fn build_highlighted_layout_job_with_spell_fast_path_and_merging_parity() {
    let pal = theme::palette(ThemeSpec::Dark);
    let font = FontId::monospace(14.0);
    let tok = |start, end, kind| TokenSpan {
        start,
        end,
        kind,
        drawing_after: false,
    };
    let err = |start, end, soft| SpellErrorInfo {
        start,
        end,
        word: String::new(),
        suggestions: Vec::new(),
        soft,
    };

    // Single error inside plain span (leading + soft error + trailing), exact-span error,
    // adjacent plain spans with no spell error, and error followed by invalid entry.
    let text = r"{\b1}Typeset hello wrld  end";
    let spans = vec![
        tok(0, 1, TokenKind::OverrideBrace),
        tok(1, 3, TokenKind::TagName),
        tok(3, 4, TokenKind::TagValue),
        tok(4, 5, TokenKind::OverrideBrace),
        tok(5, 13, TokenKind::PlainText), // "Typeset " -> err(5..12)
        tok(13, 24, TokenKind::PlainText), // "hello wrld " -> err(19..23) inside span
        tok(24, 25, TokenKind::PlainText), // " " -> merged with next PlainText
        tok(25, 28, TokenKind::PlainText), // "end" -> valid err then invalid zero-len err
    ];
    let errs = vec![
        err(5, 12, false),
        err(19, 23, true),
        err(25, 28, false),
        err(29, 29, false), // invalid empty out-of-bounds following err(25..28)
    ];

    let job = build_highlighted_layout_job_with_spell(text, &spans, &errs, &pal, &font, 640.0);
    assert_eq!(job.text, text);

    let ranges: Vec<(usize, usize, bool)> = job
        .sections
        .iter()
        .map(|s| {
            (
                s.byte_range.start.0,
                s.byte_range.end.0,
                s.format.underline != Stroke::NONE,
            )
        })
        .collect();
    assert_eq!(
        ranges,
        vec![
            (0, 1, false),   // {
            (1, 3, false),   // \b
            (3, 4, false),   // 1
            (4, 5, false),   // }
            (5, 12, true),   // Typeset (hard underline)
            (12, 19, false), // " hello " merged across spans 13..24!
            (19, 23, true),  // wrld (soft underline)
            (23, 25, false), // "  " merged across 23..24 + 24..25!
            (25, 28, true),  // end (hard underline)
        ]
    );
}

#[test]
fn sync_active_line_tracks_doc_identity_at_matching_index_and_revision() {
    let mut s1 = ScriptFile::new_default();
    s1.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Main doc line",
        ));
    let mut s2 = ScriptFile::new_default();
    s2.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Second doc line",
        ));

    let doc_main = DocumentController::new(s1);
    let doc_second = DocumentController::new(s2);
    assert_eq!(doc_main.active_line(), Some(0));
    assert_eq!(doc_second.active_line(), Some(0));
    assert_eq!(doc_main.revision(), doc_second.revision());

    let mut st = EditBoxState::default();
    st.set_target_doc_slot(0);
    st.sync_active_line(&doc_main, None);
    assert_eq!(st.text_buf, "Main doc line");

    st.set_target_doc_slot(1);
    st.sync_active_line(&doc_second, None);
    assert_eq!(st.target_doc_slot, 1);
    assert_eq!(st.text_buf, "Second doc line");
}

#[test]
fn invalidate_cache_preserves_selection_across_consecutive_formatting_hotkeys() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Hello world",
        ));
    let mut doc = DocumentController::new(script);
    let mut st = EditBoxState::default();
    st.sync_active_line(&doc, None);
    st.last_sel_start_byte = 6;
    st.last_sel_end_byte = 11;
    st.last_cursor_byte = 11;
    st.cursor_char_index = Some(11);

    // First Ctrl+B style edit + external sync via invalidate_cache (never sets active_line=None).
    let res1 = toggle_bold(
        &st.text_buf,
        TextSelection::clamped(st.last_sel_start_byte, st.last_sel_end_byte, &st.text_buf),
        &st.style_buf,
        &doc.script().styles().cloned().collect::<Vec<_>>(),
    );
    st.text_buf = res1.text.clone();
    st.last_sel_start_byte = res1.selection.start;
    st.last_sel_end_byte = res1.selection.end;
    st.last_cursor_byte = res1.selection.end;
    let _ = doc.amend_text(0, "bold", &res1.text);

    st.invalidate_cache();
    st.sync_active_line(&doc, None);
    assert_eq!(st.active_line, Some(0));
    assert_eq!(st.original_snapshot, "Hello world");
    assert_eq!(
        (st.last_sel_start_byte, st.last_sel_end_byte),
        (res1.selection.start, res1.selection.end)
    );

    let res2 = toggle_italic(
        &st.text_buf,
        TextSelection::clamped(st.last_sel_start_byte, st.last_sel_end_byte, &st.text_buf),
        &st.style_buf,
        &doc.script().styles().cloned().collect::<Vec<_>>(),
    );
    assert!(
        res2.text.contains("\\b1") && res2.text.contains("\\i1"),
        "consecutive Ctrl+B -> Ctrl+I must keep word selection, got {:?}",
        res2.text
    );
}

#[test]
fn amend_text_then_start_edit_commits_on_line_switch() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Line 0",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(300),
        AssTime::from_cs(500),
        "Line 1",
    ));
    let mut doc = DocumentController::new(script);
    let mut st = EditBoxState::default();
    st.sync_active_line(&doc, None);

    // Edit text in-place (`amend_text`) and sync fast path before editing Start.
    let _ = doc.amend_text(0, "typing", "Edited Line 0");
    st.sync_active_line(&doc, None);
    assert_eq!(st.text_buf, "Edited Line 0");

    // Edit Start buffer and switch active line to 1.
    st.start_buf = "0:00:02.00".to_owned();
    st.dirty_time_field = Some(TimeFieldKind::Start);
    doc.set_selection(Some(1), &[1]);
    assert!(
        commit_dirty_time_on_line_switch(&mut doc, &mut st, None),
        "time edit after amend_text fast path must commit cleanly on line switch"
    );
    let ev0 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0");
    assert_eq!(ev0.start(), AssTime::from_cs(200));
    assert_eq!(ev0.text(), "Edited Line 0");
}

#[test]
fn duration_edit_across_selected_rows_uses_modify_event_times() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        for i in 0..10 {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 50),
                "Line",
            ));
        }
    }
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &(0..10).collect::<Vec<_>>());
    let mut st = EditBoxState::default();
    st.sync_active_line(&doc, None);
    st.dur_buf = "0:00:01.20".to_owned();
    let snap = st.cached_event.clone().expect("snap");
    assert!(commit_time_field(
        &mut doc,
        &mut st,
        0,
        &snap,
        TimeFieldKind::Duration,
        None
    ));
    let ev5 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(5))
        .expect("ev5");
    assert_eq!(ev5.start(), AssTime::from_cs(500));
    assert_eq!(ev5.end(), AssTime::from_cs(620));
}

#[test]
fn radio_time_frame_switch_uses_latest_cached_event_after_start_edit() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Line 0",
        ));
    let shared = Rc::new(RefCell::new((
        DocumentController::new(script),
        EditBoxState::default(),
    )));
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    harness.run();
    assert_eq!(shared.borrow().1.start_buf, "0:00:01.00");

    // Focus Start, edit to 4.00s, then click the Frame radio (which loses Start focus & toggles
    // frame_mode in the same UI pass).
    harness.get_by_label("Start").focus();
    harness.run();
    shared.borrow_mut().1.start_buf = "0:00:04.00".to_owned();
    harness.get_by_label("Frame").click();
    harness.run();

    let st = &shared.borrow().1;
    assert!(st.frame_mode);
    assert_ne!(
        st.start_buf, "24",
        "toggling Frame right after editing Start must not revert to stale 1.00s (frame 24)"
    );
    assert_eq!(
        st.start_buf, "96",
        "4.00s at fallback CFR 23.976fps is frame 96"
    );
}

#[test]
fn actor_effect_suggestion_cache_hits_on_unchanged_non_text_revision() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..500 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 10),
            AssTime::from_cs(i * 10 + 10),
            "Line",
        );
        ev.set_name(if i % 2 == 0 { "Alice" } else { "Bob" }.to_owned());
        sec.push_event(ev);
    }
    let mut cache = ComboSuggestionCache::default();
    let s1 = cache.suggestions(&script, 1, 1, true, "al", 8).to_vec();
    assert_eq!(s1, vec!["Alice".to_owned()]);
    assert!(cache.valid && cache.last_query_valid);
    let ptr_before = cache.filtered.as_ptr();
    let cap_before = cache.filtered.capacity();

    let s2 = cache.suggestions(&script, 1, 1, true, "al", 8).to_vec();
    assert_eq!(s2, vec!["Alice".to_owned()]);
    assert_eq!(cache.filtered.as_ptr(), ptr_before);
    assert_eq!(cache.filtered.capacity(), cap_before);
}

#[test]
fn w15_row_heights_match_bar_row_height_and_row3_single_line() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Hello W15",
        ));
    let state = EditBoxState {
        bar_row_height: 24.0,
        ..Default::default()
    };
    let shared = Rc::new(RefCell::new((DocumentController::new(script), state)));
    let pal = theme::palette(theme::ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });

    let comment_rect = harness.get_by_label("Comment").rect();
    let start_rect = harness.get_by_label("Start").rect();
    let bold_rect = harness.get_by_label("Bold").rect();
    let show_orig_rect = harness.get_by_label("Show Original").rect();
    let text_rect = harness.get_by_label("Subtitle Text").rect();
    // Outer top margin >= 5.0 px above Row 1.
    assert!(
        comment_rect.top() >= 5.0 - 0.5,
        "EditBox top padding should be >= 5.0 px (comment={comment_rect:?})"
    );
    // Row 3 stays strictly on one horizontal line centered with Bold and Show Original.
    assert!(
        (bold_rect.center().y - show_orig_rect.center().y).abs() < 2.0,
        "Row 3 controls must stay on a single line (bold={bold_rect:?}, show_orig={show_orig_rect:?})"
    );
    // Vertical gaps between Row 1 -> Row 2 -> Row 3 -> Subtitle Text are >= 5.0 px (EDITBOX_ROW_GAP_Y = 6.0),
    // and Row 2 -> Row 3 pitch matches bar_h + EDITBOX_ROW_GAP_Y (= 30.0).
    let gap_1_2 = start_rect.top() - comment_rect.bottom();
    let gap_2_3 = bold_rect.top() - start_rect.bottom();
    let gap_3_text = text_rect.top() - bold_rect.bottom();
    assert!(
        gap_1_2 >= 5.0 && gap_2_3 >= 5.0 && gap_3_text >= 5.0,
        "EditBox vertical gaps must be >= 5.0 px (g12={gap_1_2}, g23={gap_2_3}, g3t={gap_3_text})"
    );
    assert!(
        bold_rect.top() > start_rect.top()
            && (bold_rect.center().y - start_rect.center().y - (24.0 + EDITBOX_ROW_GAP_Y)).abs()
                < 4.0,
        "Row 2..3 pitch should track bar_row_height + EDITBOX_ROW_GAP_Y (start={start_rect:?}, bold={bold_rect:?})"
    );
}

#[test]
fn w15_layer_and_margins_live_commit_and_clear_to_zero_without_snap() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    let mut ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Numeric fields",
    );
    ev.set_layer(5);
    ev.set_margin_l(12);
    script.ensure_events_section_mut().push_event(ev);
    let shared = Rc::new(RefCell::new((
        DocumentController::new(script),
        EditBoxState::default(),
    )));
    let pal = theme::palette(theme::ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    harness.run();
    assert_eq!(shared.borrow().1.margin_l_buf, "12");
    assert_eq!(shared.borrow().1.layer_buf, "5");

    // Focus Left margin and delete both digits (`12` -> ``) via keyboard.
    harness.get_by_label("Left margin").focus();
    harness.run();
    for _ in 0..2 {
        harness.key_press(egui::Key::End);
        harness.key_press(egui::Key::Backspace);
        harness.run();
    }
    {
        let g = shared.borrow();
        let ev0 =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev0");
        assert_eq!(
            ev0.margin_l(),
            1,
            "Opus #6: first Backspace 12->1 commits 1, second Backspace 1->empty must NOT prematurely commit 0"
        );
        assert_eq!(
            g.1.margin_l_buf, "",
            "focused empty box must remain empty without snapping to '0' under caret"
        );
    }

    // Typing `25` while focused live-commits 25 cleanly.
    harness.get_by_label("Left margin").type_text("25");
    harness.run();
    {
        let g = shared.borrow();
        let ev0 =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev0");
        assert_eq!(ev0.margin_l(), 25);
        assert_eq!(g.1.margin_l_buf, "25");
    }

    // Clear Layer completely -> preserves 5 while typing, Enter commits 0 and normalizes to "0".
    harness.get_by_label("Layer").focus();
    harness.run();
    harness.key_press(egui::Key::End);
    harness.key_press(egui::Key::Backspace);
    harness.run();
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .layer(),
        5,
        "Opus #6: clearing Layer via Backspace must preserve existing layer until blur/Enter"
    );
    assert_eq!(shared.borrow().1.layer_buf, "");
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(shared.borrow().1.layer_buf, "0");
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .layer(),
        0
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w15_time_mode_live_commits_while_frame_mode_waits_for_enter_or_blur() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn focus_and_set_caret(ctx: &egui::Context, range: egui::text::CCursorRange) {
        let id = ctx.memory(egui::Memory::focused).expect("focused field id");
        if let Some(mut te_state) = egui::TextEdit::load_state(ctx, id) {
            te_state.cursor.set_char_range(Some(range));
            te_state.store(ctx, id);
        }
    }

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(400),
            "Timing live vs frame",
        ));
    let shared = Rc::new(RefCell::new((
        DocumentController::new(script),
        EditBoxState::default(),
    )));
    let pal = theme::palette(theme::ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    harness.run();

    // 1. Time mode: typing in Start (`0:00:01.00` -> `0:00:02.00`) commits IMMEDIATELY before blur/Enter.
    harness.get_by_label("Start").focus();
    harness.run();
    focus_and_set_caret(
        &harness.ctx,
        egui::text::CCursorRange::one(egui::text::CCursor::new(6)),
    );
    harness.get_by_label("Start").type_text("2");
    harness.run();
    {
        let g = shared.borrow();
        let ev0 =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev0");
        assert_eq!(
            ev0.start(),
            AssTime::from_cs(200),
            "Time mode must live-commit"
        );
        assert_eq!(
            g.1.dur_buf, "0:00:02.00",
            "Duration updates live with Start"
        );
        assert_eq!(g.1.last_committed_time_edit, Some((0, true, false)));
    }

    // Undo collapses the live Time-mode amend cleanly back to 1.00s.
    shared.borrow_mut().0.undo().expect("undo live start edit");
    harness.run();
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .start(),
        AssTime::from_cs(100)
    );

    // 2. Frame mode: typing digits waits for Enter or blur before mutating doc.
    harness.get_by_label("Frame").click();
    harness.run();
    harness.get_by_label("Start").focus();
    harness.run();
    focus_and_set_caret(
        &harness.ctx,
        egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(10)),
    );
    harness.get_by_label("Start").type_text("48");
    harness.run();
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .start(),
        AssTime::from_cs(100),
        "Frame mode typing must NOT commit before Enter/blur"
    );

    harness.key_press(egui::Key::Enter);
    harness.run();
    let ev0_after = shared
        .borrow()
        .0
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0")
        .start();
    assert!(
        ev0_after >= AssTime::from_cs(195),
        "Frame mode must commit on Enter (got {ev0_after:?})"
    );
}

#[test]
fn b02_commit_pending_time_field_flushes_uncommitted_frame_mode_edit() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(tc.frame_to_time_cs(10, TimeType::Start)),
            AssTime::from_cs(tc.frame_to_time_cs(33, TimeType::End)),
            "B02 frame edit",
        ));
    let doc = DocumentController::new(script);
    let mut st = EditBoxState {
        frame_mode: true,
        ..EditBoxState::default()
    };
    st.sync_active_line(&doc, Some(&tc));
    assert!(!st.has_pending_time_edit());

    let shared = Rc::new(RefCell::new((doc, st)));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let tc_c = tc.clone();
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut d, ref mut s) = *g;
            let _ = show_edit_box(ui, d, s, Some(&tc_c), &pal, &cat);
        });
    harness.run();

    // Type new Start frame "48" WITHOUT pressing Enter or blurring.
    harness.get_by_label("Start").focus();
    harness.run();
    {
        let id = harness
            .ctx
            .memory(egui::Memory::focused)
            .expect("start focused");
        if let Some(mut te_state) = egui::TextEdit::load_state(&harness.ctx, id) {
            te_state
                .cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(10),
                )));
            te_state.store(&harness.ctx, id);
        }
    }
    harness.get_by_label("Start").type_text("48");
    harness.run();

    {
        let mut g = shared.borrow_mut();
        let (ref mut d, ref mut s) = *g;
        assert!(s.has_pending_time_edit());
        assert!(s.commit_pending_time_field(d, Some(&tc)));
        assert!(!s.has_pending_time_edit());
        assert_eq!(s.last_committed_time_edit, Some((0, true, true)));
        assert!(d.is_dirty());
        let ev0 = d
            .script()
            .events_section()
            .and_then(|sec| sec.get_event(0))
            .expect("ev0");
        assert_eq!(
            ev0.start().as_cs(),
            tc.frame_to_time_cs(48, TimeType::Start)
        );
        assert_eq!(ev0.end().as_cs(), tc.frame_to_time_cs(48, TimeType::End));
    }
}

#[test]
fn b09_edit_style_combo_updates_ab_colour_swatches_immediately() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let raw = "[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,36,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1
Style: SignCyan,Arial,42,&H00FFE080,&H00112233,&H00445566,&H00778899,0,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1
[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Style switch test
";
    let shared = Rc::new(RefCell::new((
        DocumentController::new(ass_core::parse_ass(raw).value),
        EditBoxState::default(),
    )));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    harness.run();
    assert_eq!(shared.borrow().1.colour_swatches[0], Color32::WHITE);

    // Open Style combo and pick SignCyan.
    harness
        .get_by_role_and_label(egui::accesskit::Role::ComboBox, "Style")
        .click();
    harness.run();
    harness.get_by_label("SignCyan").click();
    harness.run();

    let swatches = shared.borrow().1.colour_swatches;
    assert_eq!(swatches[0], Color32::from_rgb(0x80, 0xE0, 0xFF));
    assert_eq!(swatches[1], Color32::from_rgb(0x33, 0x22, 0x11));
    assert_eq!(swatches[2], Color32::from_rgb(0x66, 0x55, 0x44));
    assert_eq!(swatches[3], Color32::from_rgb(0x99, 0x88, 0x77));
}

#[test]
fn b19_frame_mode_duration_zero_and_one_frame_roundtrip() {
    let tc = Timecodes::from_cfr(24_000, 1_001).expect("cfr");
    let sf = 10u32;
    let t_start = AssTime::from_cs(tc.frame_to_time_cs(sf, TimeType::Start));
    let t_one_end = AssTime::from_cs(tc.frame_to_time_cs(sf, TimeType::End));
    let t_24_end = AssTime::from_cs(tc.frame_to_time_cs(33, TimeType::End));

    let mut out = String::new();
    // 0-duration displays "0"
    format_duration_field(t_start, t_start, true, Some(&tc), &mut out);
    assert_eq!(out, "0");
    // 1-frame sign (sf == ef) displays "1"
    format_duration_field(t_start, t_one_end, true, Some(&tc), &mut out);
    assert_eq!(out, "1");
    // Frames 10..=33 displays "24"
    format_duration_field(t_start, t_24_end, true, Some(&tc), &mut out);
    assert_eq!(out, "24");

    // Roundtrip commits: "0" -> end == start, "1" -> end == End(sf).
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(t_start, t_24_end, "Sign"));
    let mut doc = DocumentController::new(script);
    let mut st = EditBoxState {
        frame_mode: true,
        ..EditBoxState::default()
    };
    st.sync_active_line(&doc, Some(&tc));
    assert_eq!(st.dur_buf, "24");

    "1".clone_into(&mut st.dur_buf);
    let snap1 = st.cached_event.clone().expect("snap1");
    assert!(commit_time_field(
        &mut doc,
        &mut st,
        0,
        &snap1,
        TimeFieldKind::Duration,
        Some(&tc)
    ));
    let ev1 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev1");
    assert_eq!(ev1.end(), t_one_end);
    assert_eq!(st.dur_buf, "1");

    "0".clone_into(&mut st.dur_buf);
    let snap0 = st.cached_event.clone().expect("snap0");
    assert!(commit_time_field(
        &mut doc,
        &mut st,
        0,
        &snap0,
        TimeFieldKind::Duration,
        Some(&tc)
    ));
    let ev0 = doc
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0");
    assert_eq!(ev0.end(), t_start);
    assert_eq!(st.dur_buf, "0");
}

fn set_focused_ccursor(ctx: &egui::Context, pos: usize) {
    let id = ctx.memory(egui::Memory::focused).expect("focused widget");
    if let Some(mut te_state) = egui::TextEdit::load_state(ctx, id) {
        te_state
            .cursor
            .set_char_range(Some(egui::text::CCursorRange::one(
                egui::text::CCursor::new(pos),
            )));
        te_state.store(ctx, id);
    }
}

#[test]
fn b20_11_char_overwrite_edit_supports_10_hour_timestamps() {
    // 11-byte HH:MM:SS.cc overwrite editing ("10:00:00.00").
    let mut buf11 = "210:00:00.00".to_owned();
    let next11 = apply_time_overwrite_edit("10:00:00.00", &mut buf11);
    assert_eq!(buf11, "20:00:00.00");
    assert_eq!(next11, Some(1));

    // Digit at index 1 skips colon at index 2 -> next caret = 3.
    let mut buf11_h2 = "130:00:00.00".to_owned();
    let next_h2 = apply_time_overwrite_edit("10:00:00.00", &mut buf11_h2);
    assert_eq!(buf11_h2, "13:00:00.00");
    assert_eq!(next_h2, Some(3));

    // Tens-of-minutes > '5' (slot 3) and tens-of-seconds > '5' (slot 6) rejected.
    let mut buf11_bad_m = "10:600:00.00".to_owned();
    assert_eq!(
        apply_time_overwrite_edit("10:00:00.00", &mut buf11_bad_m),
        Some(3)
    );
    assert_eq!(buf11_bad_m, "10:00:00.00");
    let mut buf11_bad_s = "10:00:700.00".to_owned();
    assert_eq!(
        apply_time_overwrite_edit("10:00:00.00", &mut buf11_bad_s),
        Some(6)
    );
    assert_eq!(buf11_bad_s, "10:00:00.00");

    // Deleting a digit replaces with '0' on 11-byte mask; deleting ':' preserves it.
    let mut buf11_del = "10:00:10.00".to_owned();
    buf11_del.remove(6);
    assert_eq!(
        apply_time_overwrite_edit("10:00:10.00", &mut buf11_del),
        Some(6)
    );
    assert_eq!(buf11_del, "10:00:00.00");
}

#[test]
fn b20_time_mode_focus_baseline_and_11_char_widget_edit() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Focus baseline preservation during live Time-mode typing (`show_edit_box`).
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(6_000), // 0:01:00.00
            AssTime::from_cs(6_500), // 0:01:05.00
            "Baseline",
        ));
    let shared = Rc::new(RefCell::new((
        DocumentController::new(script),
        EditBoxState::default(),
    )));
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(egui::vec2(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    harness.run();

    // Focus End (`0:01:05.00`), overwrite '1'->'0' (transient `0:00:05.00`), then '0'->'2'.
    harness.get_by_label("End").focus();
    harness.run();
    set_focused_ccursor(&harness.ctx, 3);
    harness.get_by_label("End").type_text("0");
    harness.run();
    {
        let g = shared.borrow();
        let ev =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev");
        assert_eq!(ev.start(), AssTime::from_cs(500));
        assert_eq!(ev.end(), AssTime::from_cs(500));
    }

    // Move caret back to slot 3 and type '2' -> `0:02:05.00`: Start MUST restore to 0:01:00.00.
    set_focused_ccursor(&harness.ctx, 3);
    harness.get_by_label("End").type_text("2");
    harness.run();
    {
        let g = shared.borrow();
        let ev =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev");
        assert_eq!(
            ev.start(),
            AssTime::from_cs(6_000),
            "Start must restore to focus baseline 0:01:00.00 instead of remaining clamped"
        );
        assert_eq!(ev.end(), AssTime::from_cs(12_500));
    }

    // Test 11-byte >= 10:00:00.00 overwrite edit inside Start TextEdit widget.
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let ev_10h = AssEvent::dialogue(
            AssTime::from_cs(3_600_000), // 10:00:00.00
            AssTime::from_cs(3_600_500), // 10:00:05.00
            "10h",
        );
        doc.commit(
            "set 10h",
            EditCommand::ModifyEvent {
                index: 0,
                before: Box::new(
                    doc.script()
                        .events_section()
                        .and_then(|s| s.get_event(0))
                        .expect("ev")
                        .clone(),
                ),
                after: Box::new(ev_10h),
            },
            document::CommitType::TIMES,
        )
        .expect("commit");
        st.sync_active_line(doc, None);
    }
    harness.run();
    assert_eq!(shared.borrow().1.start_buf, "10:00:00.00");
    harness.get_by_label("Start").focus();
    harness.run();
    set_focused_ccursor(&harness.ctx, 0);
    harness.get_by_label("Start").type_text("0");
    harness.run();
    assert_eq!(shared.borrow().1.start_buf, "00:00:00.00");
}

#[test]
#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
fn w16_editbox_square_numeric_boxes_and_max_chars_tint() {
    fn collect_shapes(s: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
        if let egui::epaint::Shape::Vec(v) = s {
            for c in v {
                collect_shapes(c, out);
            }
        } else {
            out.push(s.clone());
        }
    }
    let mut ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Hello");
    ev.set_layer(2);
    ev.set_margin_l(5);
    ev.set_margin_r(6);
    ev.set_margin_v(7);
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().push_event(ev);
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    assert_eq!(state.max_chars_per_line, 40);
    assert!(state.enable_call_tips);
    assert!(state.overwrite_time_boxes);
    assert!(state.enable_syntax_highlighting);
    assert!(state.ignore_whitespace);
    assert!(state.ignore_punctuation);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();

    let run_once = |doc: &mut DocumentController, st: &mut EditBoxState| {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(1024.0, 260.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
                });
            },
        );
        out.textures_delta.clear();
        out
    };

    // 1) Normal <= 40 chars and <= 2 digit numeric boxes -> exact square `bar_row_height x bar_row_height`.
    let out1 = run_once(&mut doc, &mut state);
    let upd1 = out1
        .platform_output
        .accesskit_update
        .expect("accesskit update");
    let find_bounds = |upd: &egui::accesskit::TreeUpdate, label: &str| -> egui::Rect {
        let b = upd
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(label))
            .and_then(|(_, n)| n.bounds())
            .expect(label);
        egui::Rect::from_min_max(
            Pos2::new(b.x0 as f32, b.y0 as f32),
            Pos2::new(b.x1 as f32, b.y1 as f32),
        )
    };
    let side = state.bar_row_height;
    for lbl in [
        "Layer",
        "Left margin",
        "Right margin",
        "Vertical margin",
        "Maximum line length",
    ] {
        let r = find_bounds(&upd1, lbl);
        assert!(
            (r.width() - side).abs() < 0.5 && (r.height() - side).abs() < 0.5,
            "{lbl} must be exact square {side}x{side}, got {r:?}"
        );
    }

    // Subtitle text editor uses custom EDIT_BOX_FONT_FAMILY_NAME when registered.
    let galleys = ui_theme::galley_check::text_galleys(&out1.shapes);
    let txt_gal = galleys
        .iter()
        .find(|g| g.job.text == "Hello")
        .expect("subtitle text galley");
    assert!(
        txt_gal.job.sections.iter().all(|s| matches!(
            &s.format.font_id.family,
            FontFamily::Name(n) if n.as_ref() == ui_theme::EDIT_BOX_FONT_FAMILY_NAME
        )),
        "EditBox text editor must use EDIT_BOX_FONT_FAMILY_NAME"
    );

    // 2) >= 3 digits expands width smoothly, and > max_chars_per_line (40) tints counter box with theme warning.
    commit_field_for_selection(&mut doc, 0, "wide margin", |ev| {
        ev.set_margin_l(120);
        ev.set_text("A".repeat(45));
    });
    state.sync_active_line(&doc, None);
    let out2 = run_once(&mut doc, &mut state);
    let upd2 = out2
        .platform_output
        .accesskit_update
        .expect("accesskit update 2");
    let ml_r = find_bounds(&upd2, "Left margin");
    assert!(
        ml_r.width() > side + 2.0 && (ml_r.height() - side).abs() < 0.5,
        "3-digit Left margin must expand width while keeping height={side}: {ml_r:?}"
    );
    let max_len_r = find_bounds(&upd2, "Maximum line length");
    let warn_col = rgba(pal.warning);
    let mut shapes2 = Vec::new();
    for cs in &out2.shapes {
        collect_shapes(&cs.shape, &mut shapes2);
    }
    assert!(
        shapes2.iter().any(|s| matches!(
            s,
            egui::epaint::Shape::Rect(r)
                if (r.rect.center() - max_len_r.center()).length() < 1.0
                    && r.stroke.color == warn_col
        )),
        "exceeding max_chars_per_line must paint warning border/tint around Row 1 counter"
    );
}

#[test]
fn w16_editbox_call_tip_lookup_for_ass_tags() {
    let required_tags = [
        "pos", "move", "org", "fad", "fade", "t", "clip", "iclip", "blur", "be", "bord", "xbord",
        "ybord", "shad", "xshad", "yshad", "fn", "fs", "fscx", "fscy", "fsp", "frz", "frx", "fry",
        "fax", "fay", "an", "a", "c", "1c", "2c", "3c", "4c", "alpha", "1a", "2a", "3a", "4a", "k",
        "kf", "ko", "K", "r", "p", "pbo", "q", "b", "i", "u", "s",
    ];
    for tag in required_tags {
        let sample = match tag {
            "fn" => r"{\fnArial}",
            "r" => r"{\rDefault}",
            _ => &format!(r"{{\{tag}1}}"),
        };
        let tip = lookup_ass_call_tip(sample, sample.len() - 1)
            .unwrap_or_else(|| panic!("missing call tip for ASS tag \\{tag} in {sample}"));
        assert!(!tip.0.is_empty() && !tip.1.is_empty());
    }

    // Outside `{...}` returns None; nested `\t(0,500,\fscx120)` differentiates outer `\t` vs inner `\fscx`.
    let nested = r"{\t(0,500,\fscx120)}Hello";
    assert!(lookup_ass_call_tip(nested, nested.len()).is_none());
    let t_caret = r"{\t(0,50".len();
    assert!(
        lookup_ass_call_tip(nested, t_caret)
            .expect("t tip")
            .0
            .starts_with(r"\t(")
    );
    let fscx_caret = r"{\t(0,500,\fscx12".len();
    assert!(
        lookup_ass_call_tip(nested, fscx_caret)
            .expect("fscx tip")
            .0
            .starts_with(r"\fscx")
    );
    // Partial prefix `\bl` must not falsely trigger `\b`.
    assert!(lookup_ass_call_tip(r"{\bl}", 4).is_none());

    // Render focused EditBox inside `{\pos(100,200)}` -> tooltip paints without stealing focus.
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\pos(100,200)}Hi",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let ctx = egui::Context::default();
    ctx.set_fonts(fonts);
    let mut run_focus = |st: &mut EditBoxState| {
        st.last_cursor_byte = 6; // inside \pos(
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(800.0, 240.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let edit_id = ui.make_persistent_id(("edit_box", 0u8));
                    ui.memory_mut(|m| m.request_focus(edit_id));
                    let _ = show_edit_box(ui, &mut doc, st, None, &pal, &cat);
                });
            },
        );
        out.textures_delta.clear();
        out
    };
    let _ = run_focus(&mut state);
    set_focused_ccursor(&ctx, 6);
    let _ = run_focus(&mut state);
    let out_tip = run_focus(&mut state);
    assert!(state.text_has_focus, "call-tip must never steal focus");
    let galleys = ui_theme::galley_check::text_galleys(&out_tip.shapes);
    let texts: Vec<&str> = galleys.iter().map(|g| g.job.text.as_str()).collect();
    assert_eq!(
        state.last_cursor_byte, 6,
        "cursor byte mismatch; texts={texts:?}"
    );
    assert!(
        galleys.iter().any(|g| g.job.text.contains(r"\pos(x,y)")),
        "expected \\pos(x,y) call-tip tooltip when focused inside {{\\pos}}, got texts={texts:?}"
    );

    state.enable_call_tips = false;
    let out_no_tip = run_focus(&mut state);
    let galleys2 = ui_theme::galley_check::text_galleys(&out_no_tip.shapes);
    assert!(
        !galleys2.iter().any(|g| g.job.text == r"\pos(x,y)"),
        "enable_call_tips=false must hide call-tip tooltip"
    );
}

#[test]
fn w16_editbox_char_count_ignore_whitespace_and_punctuation() {
    let text = r"{\an8}Hello, world!\Nhappy\hday?";
    // line1 visible: "Hello, world!" (13 total, 12 non-ws, 11 non-punct, 10 letters)
    // line2 visible: "happy\hday?"   (10 with \h, 9 without \h, 9/8 without `?`)
    assert_eq!(
        count_visible_chars_and_cps_with_options(text, 100, true, true),
        (10, 18)
    );
    assert_eq!(
        count_visible_chars_and_cps_with_options(text, 100, false, true),
        (11, 20)
    );
    assert_eq!(
        count_visible_chars_and_cps_with_options(text, 100, true, false),
        (12, 21)
    );
    assert_eq!(
        count_visible_chars_and_cps_with_options(text, 100, false, false),
        (13, 23)
    );

    // Check `enable_syntax_highlighting = false` drops tag syntax color while keeping spellcheck underlines.
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\i1}wrld",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut state = EditBoxState {
        enable_syntax_highlighting: false,
        spell_errors: vec![SpellErrorInfo {
            start: 5,
            end: 9,
            word: "wrld".to_owned(),
            suggestions: vec![],
            soft: false,
        }],
        spell_errors_key: Some((0, spell_text_hash(r"{\i1}wrld"))),
        ..Default::default()
    };
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(800.0, 240.0),
            )),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_edit_box(ui, &mut doc, &mut state, None, &pal, &cat);
            });
        },
    );
    out.textures_delta.clear();
    let txt_gal = ui_theme::galley_check::text_galleys(&out.shapes)
        .into_iter()
        .find(|g| g.job.text == r"{\i1}wrld")
        .expect("plain editbox galley");
    assert!(
        txt_gal
            .job
            .sections
            .iter()
            .all(|s| s.format.color == rgba(pal.syntax_plain)),
        "enable_syntax_highlighting=false must render uniform plain text color"
    );
    assert!(
        txt_gal
            .job
            .sections
            .iter()
            .any(|s| s.format.underline != Stroke::NONE),
        "enable_syntax_highlighting=false must still retain spellcheck underlines"
    );
}

fn collect_shapes_rec(s: &egui::epaint::Shape, out: &mut Vec<egui::epaint::Shape>) {
    if let egui::epaint::Shape::Vec(v) = s {
        for c in v {
            collect_shapes_rec(c, out);
        }
    } else {
        out.push(s.clone());
    }
}

#[test]
fn w16_2b_editbox_four_corner_enclosed_input_frame_light_and_dark() {
    for spec in [ThemeSpec::Light, ThemeSpec::Dark] {
        let mut script = ScriptFile::new_default();
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::from_cs(100),
                AssTime::from_cs(300),
                "Four corner frame",
            ));
        let mut doc = DocumentController::new(script);
        doc.set_selection(Some(0), &[0]);
        let mut state = EditBoxState::default();
        let pal = theme::palette(spec);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        ctx.enable_accesskit();

        let render_once = |doc: &mut DocumentController, st: &mut EditBoxState| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(760.0, 260.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
                        });
                },
            );
            out.textures_delta.clear();
            out
        };

        let out_unfocused = render_once(&mut doc, &mut state);
        let panel_rect = state.last_panel_rect.expect("panel rect");
        let text_rect = state.last_text_edit_rect.expect("text rect");

        assert!(
            text_rect.left() - panel_rect.left() >= 5.5,
            "{spec:?}: text frame left inset >= 6 px (panel={panel_rect:?}, text={text_rect:?})"
        );
        assert!(
            panel_rect.right() - text_rect.right() >= 5.5,
            "{spec:?}: text frame right inset >= 6 px (panel={panel_rect:?}, text={text_rect:?})"
        );
        assert!(
            panel_rect.bottom() - text_rect.bottom() >= 5.5,
            "{spec:?}: text frame bottom inset >= 6 px (panel={panel_rect:?}, text={text_rect:?})"
        );

        let expected_unfocused = if is_light_palette(&pal) {
            shade_color(rgba(pal.border), -28)
        } else {
            shade_color(rgba(pal.border), 32)
        };
        let mut shapes1 = Vec::new();
        for cs in &out_unfocused.shapes {
            collect_shapes_rec(&cs.shape, &mut shapes1);
        }
        assert!(
            shapes1.iter().any(|s| matches!(
                s,
                egui::epaint::Shape::Rect(r)
                    if (r.rect.center() - text_rect.center()).length() < 1.0
                        && (r.rect.width() - text_rect.width()).abs() < 1.0
                        && r.stroke.color == expected_unfocused
            )),
            "{spec:?}: expected 4-corner unfocused stroke {expected_unfocused:?} at {text_rect:?}"
        );

        // Focusing the editor upgrades the 4-corner border to focus_ring.
        state.request_focus = true;
        let _ = render_once(&mut doc, &mut state);
        let out_focused = render_once(&mut doc, &mut state);
        assert!(state.text_has_focus);
        let focus_col = rgba(pal.focus_ring);
        let mut shapes2 = Vec::new();
        for cs in &out_focused.shapes {
            collect_shapes_rec(&cs.shape, &mut shapes2);
        }
        assert!(
            shapes2.iter().any(|s| matches!(
                s,
                egui::epaint::Shape::Rect(r)
                    if (r.rect.center() - text_rect.center()).length() < 1.0
                        && (r.rect.width() - text_rect.width()).abs() < 1.0
                        && r.stroke.color == focus_col
                        && (r.stroke.width - 1.5).abs() < 0.1
            )),
            "{spec:?}: focused EditBox must paint 1.5 px focus_ring 4-corner border"
        );
    }
}

#[test]
fn w16_2b_commit_checkmark_commits_pending_buffers_and_advances_keeping_focus() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let en = Catalog::for_locale(Locale::En);
    let vi = Catalog::for_locale(Locale::Vi);
    assert_eq!(
        en.get("editbox-commit-tip"),
        Some("Commit changes and move to next line (Enter)")
    );
    assert_eq!(
        vi.get("editbox-commit-tip"),
        Some("Xác nhận thay đổi và chuyển sang dòng tiếp theo (Enter)")
    );

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Line zero",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(400),
        AssTime::from_cs(600),
        "Line one",
    ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let state = EditBoxState {
        frame_mode: true,
        ..Default::default()
    };

    let shared = Rc::new(RefCell::new((doc, state, false, false)));
    let pal = theme::palette(ThemeSpec::Light);
    let shared_ui = Rc::clone(&shared);
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut d, ref mut st, ref mut saw_adv, ref mut saw_create) = *g;
            let _ = show_edit_box(ui, d, st, None, &pal, &en);
            *saw_adv |= st.commit_advance_requested;
            *saw_create |= st.commit_create_next_requested;
        });
    h.run();

    // Simulate a pending frame-mode Duration edit + uncommitted Layer buffer change on line 0.
    {
        let mut g = shared.borrow_mut();
        g.1.dur_buf = "10".to_owned();
        g.1.dirty_time_field = Some(TimeFieldKind::Duration);
        g.1.layer_buf = "5".to_owned();
    }

    h.get_by_label("Commit changes").click();
    h.run();
    {
        let mut g = shared.borrow_mut();
        let ev0 =
            g.0.script()
                .events_section()
                .and_then(|s| s.get_event(0))
                .expect("ev0");
        assert_eq!(ev0.layer(), 5, "[✓] must commit buffered Row 2 layer edit");
        assert!(
            ev0.end().as_cs() != 300,
            "[✓] must commit dirty frame-mode duration before advancing"
        );
        assert_eq!(
            g.0.active_line(),
            Some(1),
            "[✓] must advance selection to next subtitle line"
        );
        assert!(g.2, "[✓] must emit commit_advance_requested");
        assert!(!g.3, "should not request create-next before last line");
        assert_eq!(g.1.text_buf, "Line one");
        assert!(
            g.1.text_has_focus,
            "[✓] advance must keep keyboard focus inside EditBox text input"
        );
        g.2 = false;
        g.3 = false;
    }

    // Clicking [✓] on the last line requests create-next and preserves focus.
    h.get_by_label("Commit changes").click();
    h.run();
    {
        let g = shared.borrow();
        assert!(
            g.2 && g.3,
            "clicking [✓] on last line must request commit_advance and commit_create_next"
        );
    }
}

#[test]
fn w16_2b_compute_non_overlapping_pos_wide_and_narrow_layouts() {
    let wide_vp = Rect::from_min_max(Pos2::ZERO, Pos2::new(1280.0, 720.0));
    let wide_panel = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1280.0, 440.0));
    let wide_text = Rect::from_min_max(Pos2::new(626.0, 355.0), Pos2::new(1274.0, 434.0));

    for dlg_size in [
        font_dialog::FONT_DIALOG_SIZE,
        color_dialog::COLOR_DIALOG_SIZE,
    ] {
        let pos = compute_non_overlapping_pos(wide_vp, wide_panel, wide_text, dlg_size);
        let dlg_rect = Rect::from_min_size(pos, dlg_size);
        assert!(
            dlg_rect.right() <= wide_panel.left() - 9.5,
            "wide layout must place dialog left of EditBox panel: dlg={dlg_rect:?}, panel={wide_panel:?}"
        );
        assert!(!dlg_rect.intersects(wide_text));
        assert!(wide_vp.contains_rect(dlg_rect));
    }

    // Narrow / SubsOnly with EditBox near top (grid below).
    let nar_vp = Rect::from_min_max(Pos2::ZERO, Pos2::new(800.0, 700.0));
    let top_panel = Rect::from_min_max(Pos2::new(0.0, 40.0), Pos2::new(800.0, 210.0));
    let top_text = Rect::from_min_max(Pos2::new(6.0, 125.0), Pos2::new(794.0, 204.0));
    for dlg_size in [
        font_dialog::FONT_DIALOG_SIZE,
        color_dialog::COLOR_DIALOG_SIZE,
    ] {
        let pos = compute_non_overlapping_pos(nar_vp, top_panel, top_text, dlg_size);
        let dlg_rect = Rect::from_min_size(pos, dlg_size);
        assert!(
            !dlg_rect.intersects(top_text),
            "top SubsOnly fallback must not intersect text box: dlg={dlg_rect:?}, text={top_text:?}"
        );
        assert!(nar_vp.contains_rect(dlg_rect));
    }

    // Narrow / SubsOnly with EditBox near bottom (grid above).
    let bot_panel = Rect::from_min_max(Pos2::new(0.0, 500.0), Pos2::new(800.0, 690.0));
    let bot_text = Rect::from_min_max(Pos2::new(6.0, 585.0), Pos2::new(794.0, 684.0));
    for dlg_size in [
        font_dialog::FONT_DIALOG_SIZE,
        color_dialog::COLOR_DIALOG_SIZE,
    ] {
        let pos = compute_non_overlapping_pos(nar_vp, bot_panel, bot_text, dlg_size);
        let dlg_rect = Rect::from_min_size(pos, dlg_size);
        assert!(
            !dlg_rect.intersects(bot_text),
            "bottom SubsOnly fallback must not intersect text box: dlg={dlg_rect:?}, text={bot_text:?}"
        );
        assert!(nar_vp.contains_rect(dlg_rect));
    }
}

#[test]
fn w16_2b_font_dialog_opens_non_overlapping_and_applies_single_undo_step() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let raw = "[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,{\\fe163\\fs32\\b1}Hello world
";
    let mut doc = DocumentController::new(ass_core::parse_ass(raw).value);
    doc.set_selection(Some(0), &[0]);
    let styles: Vec<_> = doc.script().styles().cloned().collect();
    assert_eq!(
        font_dialog::effective_encoding_at(r"{\fe163\fs32\b1}Hello world", "Default", &styles, 20),
        163
    );

    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);

    // Wide viewport with EditBox strictly on right half (left pane represents Video).
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 720.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let vp = ui.ctx().input(egui::InputState::viewport_rect);
            let edit_rect = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1272.0, 460.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut d, ref mut st) = *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &cat);
            });
            let _ = vp;
        });
    h.run();

    // Put caret at end of text and open Font dialog via Row 3 `fn` button.
    {
        let mut g = shared.borrow_mut();
        let end = g.1.text_buf.len();
        g.1.last_cursor_byte = end;
        g.1.last_sel_start_byte = end;
        g.1.last_sel_end_byte = end;
    }
    h.get_by_label("Font").click();
    h.run();
    h.run();

    {
        let g = shared.borrow();
        let dlg_rect = g.1.font_dialog_rect().expect("Font dialog must open");
        let text_rect = g.1.last_text_edit_rect.expect("text edit rect");
        assert!(
            !dlg_rect.intersects(text_rect),
            "Font dialog must not overlap EditBox text area: dlg={dlg_rect:?}, text={text_rect:?}"
        );
        assert!(
            dlg_rect.right() <= g.1.last_panel_rect.expect("panel").left() - 9.0,
            "Font dialog should sit to the left of EditBox panel: dlg={dlg_rect:?}"
        );
    }

    // Escape closes without changing text.
    h.key_press(Key::Escape);
    h.run();
    {
        let g = shared.borrow();
        assert!(!g.1.has_open_helper_dialog());
        assert_eq!(
            g.0.effective_event_text(0),
            Some(r"{\fe163\fs32\b1}Hello world")
        );
    }

    // Re-open, select Bold Italic + size 48 + Underline, click OK -> single atomic undo step.
    h.get_by_label("Font").click();
    h.run();
    h.run();
    h.get_by_label("Bold Italic").click();
    h.run();
    h.get_by_label("14").click();
    h.run();
    h.get_by_role_and_label(egui::accesskit::Role::CheckBox, "Underline")
        .click();
    h.run();
    h.get_by_label("OK").click();
    h.run();

    {
        let mut g = shared.borrow_mut();
        assert!(!g.1.has_open_helper_dialog());
        let txt = g.0.effective_event_text(0).expect("ev0").to_owned();
        assert!(
            txt.contains(r"\fs14") && txt.contains(r"\i1") && txt.contains(r"\u1"),
            "Font dialog OK must insert changed override tags: {txt}"
        );
        assert!(g.0.can_undo());
        let _ = g.0.undo();
        assert_eq!(
            g.0.effective_event_text(0),
            Some(r"{\fe163\fs32\b1}Hello world"),
            "Single Ctrl+Z must revert all Font dialog changes atomically"
        );
        assert!(!g.0.can_undo());
    }
}

#[test]
fn w16_2b_color_dialog_conversions_and_ass_html_roundtrip() {
    let mut tmp = String::new();
    color_dialog::format_ass_bgr_into([0x12, 0x34, 0x56], &mut tmp);
    assert_eq!(tmp, "&H563412&");
    assert_eq!(
        color_dialog::parse_ass_bgr_input("&H563412&"),
        Some([0x12, 0x34, 0x56])
    );
    color_dialog::format_html_rgb_into([0x12, 0x34, 0x56], &mut tmp);
    assert_eq!(tmp, "#123456");
    assert_eq!(
        color_dialog::parse_html_rgb_input("#123456"),
        Some([0x12, 0x34, 0x56])
    );
    let hsv_white = color_dialog::rgb_to_hsv_f64([1.0, 1.0, 1.0], 210.0);
    assert!((hsv_white[0] - 210.0).abs() < 1e-6);
    assert!((hsv_white[1] - 0.0).abs() < 1e-6);
    let back_rgb = color_dialog::rgb_f64_to_u8(color_dialog::hsl_to_rgb_f64(
        color_dialog::rgb_to_hsl_f64([0.2, 0.6, 0.85], 0.0),
    ));
    assert_eq!(back_rgb, [51, 153, 217]);
}

#[test]
fn w16_2b_color_dialog_live_preview_rollback_and_atomic_commit() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Live preview + Cancel rollback + OK single undo + recent palette MRU.
    let raw = "[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Color line
";
    let mut doc = DocumentController::new(ass_core::parse_ass(raw).value);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);

    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 720.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let edit_rect = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1272.0, 460.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut d, ref mut st) = *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &cat);
            });
        });
    h.run();

    // Open Select Color via Primary colour button.
    h.get_by_label("Primary colour (\\1c)").click();
    h.run();
    h.run();
    {
        let g = shared.borrow();
        let dlg_rect = g.1.color_dialog_rect().expect("Select Color must open");
        let text_rect = g.1.last_text_edit_rect.expect("text edit rect");
        assert!(
            !dlg_rect.intersects(text_rect),
            "Select Color must not overlap EditBox text area: dlg={dlg_rect:?}, text={text_rect:?}"
        );
    }

    // Click a palette swatch -> live preview updates active line immediately!
    let pal_swatches: Vec<_> = h.get_all_by_label("Palette swatch").collect();
    assert_eq!(pal_swatches.len(), 32, "32 palette swatches expected");
    pal_swatches[2].click(); // Red (255, 0, 0)
    h.run();
    {
        let g = shared.borrow();
        let eff = g.0.effective_event_text(0).expect("ev0");
        assert!(
            eff.contains("&H0000FF&"),
            "Selecting color inside Select Color must live-preview into EditBox line: {eff}"
        );
    }

    // Cancel restores pre-dialog line text cleanly with 0 undo steps!
    h.get_by_label("Cancel").click();
    h.run();
    {
        let g = shared.borrow();
        assert!(!g.1.has_open_helper_dialog());
        assert_eq!(g.0.effective_event_text(0), Some("Color line"));
        assert!(!g.0.can_undo(), "Cancel must not leave undo entry");
        assert!(!g.0.is_dirty(), "Cancel must restore clean dirty state");
    }

    // Re-open, edit Red/Green/Blue via HTML + Alpha, click OK -> atomic 1-step Undo.
    h.get_by_label("Primary colour (\\1c)").click();
    h.run();
    h.run();
    h.get_all_by_label("Palette swatch")
        .nth(6)
        .expect("blue swatch")
        .click(); // Blue (0,0,255)
    h.run();
    h.get_by_label("OK").click();
    h.run();

    {
        let mut g = shared.borrow_mut();
        assert!(!g.1.has_open_helper_dialog());
        let txt = g.0.effective_event_text(0).expect("ev0").to_owned();
        assert!(
            txt.contains("&HFF0000&") && !txt.contains(r"\1a"),
            "Committed color must match &HFF0000& without redundant \\1a when alpha unchanged: {txt}"
        );
        assert_eq!(g.1.recent_color_palette[0], Color32::from_rgb(0, 0, 255));
        assert!(g.0.can_undo());
        let _ = g.0.undo();
        assert_eq!(g.0.effective_event_text(0), Some("Color line"));
        assert!(!g.0.can_undo());
    }
}

#[test]
fn w16_2b_editbox_font_and_color_dialogs_localized_vi() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Xin chao",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Dark);
    let vi = Catalog::for_locale(Locale::Vi);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let shared_ui = Rc::clone(&shared);
    let mut fonts_inited = false;

    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 720.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !fonts_inited {
                ui.ctx().set_fonts(fonts.clone());
                fonts_inited = true;
            }
            let edit_rect = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1272.0, 460.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut d, ref mut st) = *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &vi);
            });
        });
    h.run();

    h.get_by_label("Phông chữ").click();
    h.run();
    h.run();
    for expected_vi in [
        "Chọn phông chữ",
        "Phông chữ:",
        "Kiểu chữ:",
        "Cỡ chữ:",
        "Hiệu ứng",
        "Mẫu thử",
        "Bảng mã:",
        "Gạch ngang",
        "Gạch chân",
        "Đồng ý",
        "Hủy",
    ] {
        assert!(
            h.query_all_by_label(expected_vi).next().is_some(),
            "missing VI Font dialog label {expected_vi:?}"
        );
    }
    h.get_by_label("Hủy").click();
    h.run();

    h.get_by_label("Màu chính (\\1c)").click();
    h.run();
    h.run();
    for expected_vi in [
        "Chọn màu",
        "Quang phổ màu",
        "Màu RGB",
        "Màu HSL",
        "Màu HSV",
        "Đỏ:",
        "Lục:",
        "Lam:",
        "Độ mờ:",
        "Đồng ý",
        "Hủy",
        "Trợ giúp",
    ] {
        assert!(
            h.query_all_by_label(expected_vi).next().is_some(),
            "missing VI Select Color label {expected_vi:?}"
        );
    }
}

#[test]
fn w16_editbox_line_switch_reuses_single_scroll_area_and_resets_offset() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..8 {
        let mut long_text = format!("Line {i}");
        for j in 0..12 {
            let _ = write!(long_text, "\\NExtra line {j} with enough text to scroll");
        }
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(u32::try_from(i * 100).unwrap_or(0)),
                AssTime::from_cs(u32::try_from(i * 100 + 100).unwrap_or(100)),
                long_text,
            ),
        );
    }
    let doc = Rc::new(RefCell::new(DocumentController::new(script)));
    doc.borrow_mut().set_selection(Some(0), &[0]);
    let state = Rc::new(RefCell::new(EditBoxState::default()));
    let pal = theme::palette(theme::ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let doc_ui = Rc::clone(&doc);
    let st_ui = Rc::clone(&state);
    let mut h = Harness::builder()
        .with_size(Vec2::new(620.0, 220.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut d = doc_ui.borrow_mut();
            let mut st = st_ui.borrow_mut();
            let _ = show_edit_box(ui, &mut d, &mut st, None, &pal, &cat);
        });
    h.run();

    // Switch through multiple lines: each line switch must settle cleanly within default max_steps
    // without allocating per-line ScrollArea state or triggering extra sizing passes.
    for target in 1..8 {
        doc.borrow_mut().set_selection(Some(target), &[target]);
        let steps = h.run();
        assert!(
            steps <= 2,
            "switching editbox to line {target} should reuse ScrollArea ID and settle in <=2 steps (took {steps})"
        );
        assert_eq!(
            state
                .borrow()
                .scroll_line_key
                .map(|(_, s, idx, _)| (s, idx)),
            Some((0, target))
        );
    }
}

#[test]
fn w16b_narrow_video_dialog_fallback_never_overlaps_editbox_or_text() {
    let vp = Rect::from_min_max(Pos2::ZERO, Pos2::new(1440.0, 850.0));
    let panel = Rect::from_min_max(Pos2::new(388.0, 140.0), Pos2::new(1440.0, 326.0));
    let text = Rect::from_min_max(Pos2::new(394.0, 232.0), Pos2::new(1434.0, 320.0));

    const {
        assert!(color_dialog::COLOR_DIALOG_SIZE.x + 16.0 <= 620.0);
    }
    for dlg_size in [
        font_dialog::FONT_DIALOG_SIZE,
        color_dialog::COLOR_DIALOG_SIZE,
    ] {
        let pos = compute_non_overlapping_pos(vp, panel, text, dlg_size);
        let dlg_rect = Rect::from_min_size(pos, dlg_size);
        assert!(
            !dlg_rect.intersects(panel),
            "narrow-Video fallback must not intersect EditBox panel: dlg={dlg_rect:?}, panel={panel:?}"
        );
        assert!(
            !dlg_rect.intersects(text),
            "narrow-Video fallback must not intersect text box: dlg={dlg_rect:?}, text={text:?}"
        );
        assert!(vp.contains_rect(dlg_rect));
    }
}

#[test]
fn w16b_vi_font_and_color_close_button_localized_and_rolls_back() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Color line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Dark);
    let vi = Catalog::for_locale(Locale::Vi);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let shared_ui = Rc::clone(&shared);
    let mut fonts_inited = false;

    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1440.0, 850.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !fonts_inited {
                ui.ctx().set_fonts(fonts.clone());
                fonts_inited = true;
            }
            let edit_rect = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1432.0, 460.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut d, ref mut st) = *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &vi);
            });
        });
    h.run();

    // 1. Font dialog exposes "Đóng cửa sổ" (NOT "Close window") and closes on click.
    h.get_by_label("Phông chữ").click();
    h.run();
    h.run();
    assert!(
        h.query_by_label("Close window").is_none(),
        "Font dialog must not expose hardcoded English Close window in vi_VN"
    );
    let font_close = h
        .query_by_role_and_label(egui::accesskit::Role::Button, "Đóng cửa sổ")
        .expect("VI Font dialog close button");
    {
        let g = shared.borrow();
        let dlg_rect = g.1.font_dialog_rect().expect("Font dialog rect");
        let ok_rect = h.get_by_label("Đồng ý").rect();
        assert!(
            ok_rect.bottom() <= dlg_rect.bottom() + 0.5,
            "Font dialog footer clipped: ok={ok_rect:?}, dlg={dlg_rect:?}"
        );
    }
    font_close.click();
    h.run();
    assert!(
        !shared.borrow().1.has_open_helper_dialog(),
        "clicking Đóng cửa sổ must close Font dialog"
    );

    // 2. Select Color dialog exposes "Đóng cửa sổ" (NOT "Close window"), widens ASS edit >= 88px,
    //    and clicking Đóng cửa sổ closes AND rolls back live preview cleanly!
    h.get_by_label("Màu chính (\\1c)").click();
    h.run();
    h.run();
    assert!(
        h.query_by_label("Close window").is_none(),
        "Select Color dialog must not expose hardcoded English Close window in vi_VN"
    );
    let ass_edit = h
        .query_by_role_and_label(egui::accesskit::Role::TextInput, "ASS:")
        .expect("ASS TextInput");
    assert!(
        ass_edit.rect().width() >= 88.0,
        "ASS hex input must be >= 88px wide so &HFFFFFF& never clips, got {}",
        ass_edit.rect().width()
    );
    let pal_swatches: Vec<_> = h.get_all_by_label("Ô bảng màu").collect();
    pal_swatches[2].click(); // Live-preview red
    h.run();
    assert!(
        shared
            .borrow()
            .0
            .effective_event_text(0)
            .expect("ev0")
            .contains("&H0000FF&")
    );
    h.get_by_role_and_label(egui::accesskit::Role::Button, "Đóng cửa sổ")
        .click();
    h.run();
    {
        let g = shared.borrow();
        assert!(!g.1.has_open_helper_dialog());
        assert_eq!(
            g.0.effective_event_text(0),
            Some("Color line"),
            "closing Select Color via Đóng cửa sổ must roll back live preview"
        );
        assert!(!g.0.can_undo());
    }
}

fn run_editbox_settled(
    doc: DocumentController,
    st: EditBoxState,
) -> (DocumentController, EditBoxState) {
    use std::cell::RefCell;
    use std::rc::Rc;

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (d, s) = &mut *g;
            let _ = show_edit_box(ui, d, s, Some(&tc), &pal, &cat);
        });
    h.run();
    drop(h);
    Rc::try_unwrap(shared).ok().expect("unique").into_inner()
}

fn run_editbox_row_switch_frame(
    doc: DocumentController,
    st: EditBoxState,
    target_row: usize,
) -> (DocumentController, EditBoxState, bool) {
    use std::cell::RefCell;
    use std::rc::Rc;

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();
    let shared = Rc::new(RefCell::new((doc, st, false)));
    let shared_ui = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (d, s, changed) = &mut *g;
            *changed = show_edit_box(ui, d, s, Some(&tc), &pal, &cat);
        });
    h.run();
    shared
        .borrow_mut()
        .0
        .set_selection(Some(target_row), &[target_row]);
    h.step();
    drop(h);
    Rc::try_unwrap(shared).ok().expect("unique").into_inner()
}

#[test]
fn p0_h06_01_and_opus_2_color_dialog_cross_doc_guard_and_same_doc_row_switch() {
    let mut main_s = ScriptFile::new_default();
    main_s
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Main line 0",
        ));
    main_s
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "Main line 1",
        ));
    let mut main_doc = DocumentController::new(main_s.clone());
    main_doc.set_selection(Some(0), &[0]);
    let mut main_doc2 = DocumentController::new(main_s.clone());
    main_doc2.set_selection(Some(0), &[0]);
    let mut main_doc_rev = DocumentController::new(main_s);
    main_doc_rev.set_selection(Some(0), &[0]);

    let mut sec_s = ScriptFile::new_default();
    sec_s
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Second subtitle untouched",
        ));
    let mut sec_doc = DocumentController::new(sec_s.clone());
    sec_doc.set_selection(Some(0), &[0]);
    let mut sec_doc_rev = DocumentController::new(sec_s);
    sec_doc_rev.set_selection(Some(0), &[0]);

    let mut st = EditBoxState::default();
    st.sync_active_line(&main_doc, None);
    st.open_color_dialog_for_doc(&mut main_doc, 1);
    assert!(st.apply_color_dialog_eyedropper_rgba([0x12, 0x34, 0x56], &mut main_doc));
    assert!(
        main_doc
            .effective_event_text(0)
            .expect("main0")
            .contains(r"\1c&H563412&")
    );

    // 1. Cross-doc guard: switching slot to Second without rolling back first MUST NOT touch
    // Second doc, even if `show_edit_box` runs on `&mut sec_doc`.
    st.set_target_doc_slot(1);
    st.invalidate_cache();
    let (sec_doc_after, _) = run_editbox_settled(sec_doc, st);
    assert_eq!(
        sec_doc_after.effective_event_text(0),
        Some("Second subtitle untouched"),
        "cross-doc slot switch must NEVER overwrite Second subtitle with Main's rollback text"
    );

    // 1b. Reverse cross-doc guard even before picking a color (Second -> Main).
    let mut st_rev = EditBoxState {
        target_doc_slot: 1,
        ..Default::default()
    };
    st_rev.sync_active_line(&sec_doc_rev, None);
    st_rev.open_color_dialog_for_doc(&mut sec_doc_rev, 1);
    assert!(st_rev.has_open_helper_dialog());
    st_rev.set_target_doc_slot(0);
    st_rev.invalidate_cache();
    let (main_rev_after, st_rev_after) = run_editbox_settled(main_doc_rev, st_rev);
    assert_eq!(
        main_rev_after.effective_event_text(0),
        Some("Main line 0"),
        "reverse cross-doc switch before picking color must NEVER overwrite Main subtitle"
    );
    assert!(!st_rev_after.has_open_helper_dialog());

    // 2. Same-doc row switch: switching from row 0 to row 1 while ColorDialog is open rolls back
    // row 0 AND reports EditBoxChangeKind::FullOrMultiRow so ui-grid refreshes row 0.
    let mut st2 = EditBoxState::default();
    st2.open_color_dialog_for_doc(&mut main_doc2, 1);
    assert!(st2.apply_color_dialog_eyedropper_rgba([0xAA, 0xBB, 0xCC], &mut main_doc2));
    let (main2_after, st2_after, changed_flag) = run_editbox_row_switch_frame(main_doc2, st2, 1);
    assert_eq!(main2_after.effective_event_text(0), Some("Main line 0"));
    assert!(
        changed_flag,
        "show_edit_box must return true on same-doc rollback"
    );
    assert_eq!(st2_after.last_edit_kind, EditBoxChangeKind::FullOrMultiRow);
    assert!(!st2_after.has_open_helper_dialog());
}

#[test]
#[allow(clippy::too_many_lines)]
fn p0_h06_02_shift_enter_commits_color_and_undo_or_typing_invalidates_stale_rollback() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Line zero",
        ));
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "Line one",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);

    // A. Shift+Enter (CommitAndAdvance) commits active ColorDialog preview before advancing.
    let mut st = EditBoxState {
        shift_enter_mode: ShiftEnterMode::CommitAndNextLine,
        request_focus: true,
        ..Default::default()
    };
    st.open_color_dialog_for_doc(&mut doc, 1);
    assert!(st.apply_color_dialog_eyedropper_rgba([0x11, 0x22, 0x33], &mut doc));

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let tc_a = tc.clone();
    let pal_a = pal.clone();
    let cat_a = cat.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (d, s) = &mut *g;
            show_edit_box(ui, d, s, Some(&tc_a), &pal_a, &cat_a);
        });
    h.run();
    h.input_mut().events.push(egui::Event::Key {
        key: Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    });
    h.run();
    {
        let g = shared.borrow();
        assert_eq!(g.0.active_line(), Some(1));
        assert!(!g.1.has_open_helper_dialog());
        assert!(
            g.0.effective_event_text(0)
                .expect("line 0")
                .contains(r"\1c&H332211&"),
            "Shift+Enter must preserve committed preview color on row 0"
        );
    }

    // B. External Undo (Ctrl+Z) while ColorDialog is open invalidates stale rollback.
    let mut doc_b = DocumentController::new(shared.borrow().0.script().clone());
    doc_b.set_selection(Some(0), &[0]);
    let mut st_b = EditBoxState::default();
    st_b.open_color_dialog_for_doc(&mut doc_b, 1);
    assert!(st_b.apply_color_dialog_eyedropper_rgba([0x44, 0x55, 0x66], &mut doc_b));
    let _ = doc_b.flush_amend();
    let _ = doc_b.undo(); // External commit/undo!
    assert!(st_b.invalidate_if_external_commit(&doc_b));
    assert!(!st_b.has_open_helper_dialog());

    // C. Typing in EditBox while ColorDialog is open updates rollback_text so Cancel keeps typing.
    let mut s_c = ScriptFile::new_default();
    s_c.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Hello",
        ));
    let mut doc_c = DocumentController::new(s_c);
    doc_c.set_selection(Some(0), &[0]);
    let mut eb_c = EditBoxState::default();
    eb_c.open_color_dialog_for_doc(&mut doc_c, 1);
    let shared_c = Rc::new(RefCell::new((doc_c, eb_c)));
    let shared_c_ui = Rc::clone(&shared_c);
    let mut hc = Harness::builder()
        .with_size(Vec2::new(980.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_c_ui.borrow_mut();
            let (d, s) = &mut *g;
            show_edit_box(ui, d, s, Some(&tc), &pal, &cat);
        });
    hc.run();
    hc.get_by_role_and_label(egui::accesskit::Role::MultilineTextInput, "Subtitle Text")
        .focus();
    hc.run();
    hc.input_mut()
        .events
        .push(egui::Event::Text("!".to_owned()));
    hc.run();
    hc.get_by_role_and_label(egui::accesskit::Role::Button, "Cancel")
        .click();
    hc.run();
    {
        let g = shared_c.borrow();
        assert!(!g.1.has_open_helper_dialog());
        assert!(
            g.0.effective_event_text(0).expect("ev0").contains('!'),
            "Cancelling Select Color after typing in EditBox must NOT clobber typed text"
        );
    }
}

#[test]
fn w17_03_and_w17_10_actor_effect_geometry_and_zero_clear_margins() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Zero clear test",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let st = EditBoxState::default();
    let bar_h = st.bar_row_height;
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let tc_a = tc.clone();
    let pal_a = pal.clone();
    let cat_a = cat.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (d, s) = &mut *g;
            show_edit_box(ui, d, s, Some(&tc_a), &pal_a, &cat_a);
        });
    h.run();

    // W17-03: Actor and Effect single-line inputs allocate full `bar_row_height` for centered text.
    let actor_r = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "Actor")
        .rect();
    let effect_r = h
        .get_by_role_and_label(egui::accesskit::Role::TextInput, "Effect")
        .rect();
    assert!(
        actor_r.height() >= bar_h - 1.5 && effect_r.height() >= bar_h - 1.5,
        "Actor/Effect boxes must vertically center within bar_h={bar_h}: actor={actor_r:?} effect={effect_r:?}"
    );

    // W17-10: Focus Margin L ("0") -> auto-clears to "", then blur empty -> restores "0" without undo!
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Left margin")
        .focus();
    h.run();
    assert_eq!(shared.borrow().1.margin_l_buf, "");
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Right margin")
        .focus();
    h.run();
    assert_eq!(shared.borrow().1.margin_l_buf, "0");
    assert_eq!(shared.borrow().1.margin_r_buf, "");
    assert!(
        !shared.borrow().0.can_undo(),
        "empty blur back to 0 must NOT create a bogus undo entry"
    );

    // Focus Layer ("0") -> cleared to "", typing '2' produces "2" (NOT "02").
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Layer")
        .focus();
    h.run();
    assert_eq!(shared.borrow().1.layer_buf, "");
    h.input_mut().events.push(egui::Event::Text("2".to_owned()));
    h.run();
    assert_eq!(shared.borrow().1.layer_buf, "2");
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .map(AssEvent::layer),
        Some(2)
    );
}

fn verify_two_frame_preview_fonts(
    shared: &std::rc::Rc<std::cell::RefCell<(DocumentController, EditBoxState)>>,
    h: &mut Harness<'_>,
) {
    let sys_fonts: Vec<String> = ui_theme::fonts::installed_system_font_families()
        .into_iter()
        .filter(|f| f != ui_theme::fonts::DEFAULT_UI_FONT_NAME)
        .take(2)
        .collect();
    if sys_fonts.len() == 2 {
        let f1 = sys_fonts[0].clone();
        let f2 = sys_fonts[1].clone();
        assert_ne!(f1, f2);
        shared
            .borrow_mut()
            .1
            .font_dialog
            .set_preview_font_for_test(&f1);
        h.run();
        h.run();
        let fam1 = ui_theme::ensure_preview_font_family(&h.ctx, &f1, false);
        assert!(
            matches!(fam1, Some(egui::FontFamily::Name(ref n)) if n.starts_with("hlouis_sys_")),
            "Opus-#14 preview font 1 ({f1}) must activate cleanly after two frames: {fam1:?}"
        );
        shared
            .borrow_mut()
            .1
            .font_dialog
            .set_preview_font_for_test(&f2);
        h.run();
        h.run();
        let fam2 = ui_theme::ensure_preview_font_family(&h.ctx, &f2, false);
        assert!(
            matches!(fam2, Some(egui::FontFamily::Name(ref n)) if n.starts_with("hlouis_sys_")),
            "Opus-#14 preview font 2 ({f2}) must activate cleanly after two frames: {fam2:?}"
        );
        assert_ne!(
            fam1, fam2,
            "distinct font selections must yield distinct preview families"
        );
    }
}

#[test]
fn opus_14_and_h06_08_font_dialog_filter_rnd_and_utf8_boundaries() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Font preview test",
        ));
    let st_line = script.styles().next().cloned().expect("default style");
    let styles = [st_line];

    // 1. \rnd5 is NOT misparsed as \r reset in encoding, color/alpha, or call tips.
    assert_eq!(
        font_dialog::effective_encoding_at(r"{\fe163\rnd5}Hi", "Default", &styles, 14),
        163
    );
    let (_, alpha) = color_dialog::effective_channel_color_and_alpha(
        r"{\1a&H80&\rndx3}Hi",
        "Default",
        &styles,
        16,
        1,
    );
    assert_eq!(alpha, 0x80);
    assert!(lookup_ass_call_tip(r"{\rnd5}", 5).is_none());

    // 2. Non-char-boundary cursor_byte never panics.
    let utf8_text = r"{\fe163}Tiếng Việt";
    for b in 0..=utf8_text.len() + 5 {
        let _ = font_dialog::effective_encoding_at(utf8_text, "Default", &styles, b);
        let _ =
            color_dialog::effective_channel_color_and_alpha(utf8_text, "Default", &styles, b, 1);
        let _ = lookup_ass_call_tip(utf8_text, b);
    }

    // 3. Typing non-matching font filter preserves selected font name.
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut eb = EditBoxState::default();
    eb.open_font_dialog_for_doc(&mut doc);
    let initial_font = eb.font_dialog.selected_font_name().to_owned();
    assert_ne!(initial_font, "");
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();
    let shared = Rc::new(RefCell::new((doc, eb)));
    let shared_ui = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(Vec2::new(980.0, 520.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (d, s) = &mut *g;
            show_edit_box(ui, d, s, Some(&tc), &pal, &cat);
        });
    h.run();
    h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Font:")
        .focus();
    h.run();
    h.input_mut()
        .events
        .push(egui::Event::Text("zz_no_such_font_zz".to_owned()));
    h.run();
    assert_eq!(
        shared.borrow().1.font_dialog.selected_font_name(),
        initial_font
    );

    // 4. Opus-#14: Selecting two distinct installed fonts renders two-frame preview families cleanly.
    verify_two_frame_preview_fonts(&shared, &mut h);
}

#[test]
fn h06_03_time_overwrite_backspace_on_repeated_zeros_and_hour_typing() {
    // Backspace at index 9 on "0:00:00.00" removes byte 8 -> returns Some(8), never stuck at 9!
    let mut buf = "0:00:00.00".to_owned();
    buf.remove(8);
    assert_eq!(
        apply_time_overwrite_edit_with_caret("0:00:00.00", &mut buf, Some(9)),
        Some(8)
    );
    assert_eq!(buf, "0:00:00.00");

    // Backspace from index 8 hits '.' (index 7) -> backs up to Some(7).
    let mut buf_dot = "0:00:00.00".to_owned();
    buf_dot.remove(7);
    assert_eq!(
        apply_time_overwrite_edit_with_caret("0:00:00.00", &mut buf_dot, Some(8)),
        Some(7)
    );
    assert_eq!(buf_dot, "0:00:00.00");

    // Typing '0' at hour index 0 inserts at slot 0 and advances past ':' to Some(2) (NOT slot 2!).
    let mut buf_hr = "00:00:00.00".to_owned();
    assert_eq!(
        apply_time_overwrite_edit_with_caret("0:00:00.00", &mut buf_hr, Some(0)),
        Some(2)
    );
    assert_eq!(buf_hr, "0:00:00.00");
}

#[test]
fn h06_05_and_h01_03_slot_isolation_and_editbox_font_size() {
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut s0 = ScriptFile::new_default();
    s0.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            r"{\b1}Hi",
        ));
    let mut d0 = DocumentController::new(s0);
    d0.set_selection(Some(0), &[0]);

    let mut s1 = ScriptFile::new_default();
    s1.ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Plain",
        ));
    let mut d1 = DocumentController::new(s1);
    d1.set_selection(Some(0), &[0]);

    let pal = theme::palette(ThemeSpec::AquaSplash);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::FontConfig {
        edit_box_size: 17.5,
        ..ui_theme::FontConfig::default()
    };
    let style = ui_theme::build_style(&pal, false, &fonts);
    let tc = default_fallback_timecodes();

    let mut st = EditBoxState::default();
    st.set_target_doc_slot(0);
    let shared = Rc::new(RefCell::new((d0, d1, st, 0u8, 0.0_f32)));
    let shared_ui = Rc::clone(&shared);
    let cat_ui = cat.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            ui.ctx().set_global_style(style.clone());
            let mut g = shared_ui.borrow_mut();
            let (doc0, doc1, eb, slot, seen_px) = &mut *g;
            *seen_px = ui_theme::edit_box_font_size(ui);
            if *slot == 0 {
                show_edit_box(ui, doc0, eb, Some(&tc), &pal, &cat_ui);
            } else {
                show_edit_box(ui, doc1, eb, Some(&tc), &pal, &cat_ui);
            }
        });
    h.run();
    assert_eq!(shared.borrow().2.max_len_buf, "2");
    assert!((shared.borrow().4 - 17.5).abs() < 1e-3);

    {
        let mut g = shared.borrow_mut();
        g.3 = 1;
        g.2.set_target_doc_slot(1);
        g.2.invalidate_cache();
    }
    h.run();
    assert_eq!(
        shared.borrow().2.max_len_buf,
        "5",
        "H06-05: switching target_doc_slot must not reuse Main's vis_cps_cache"
    );

    // Localized call tips (H06-11)
    assert!(lookup_ass_call_tip_localized(r"{\blur2}", 5, &cat).is_some());
}

#[test]
fn bug_s1_2_s2_2_ab_colour_buttons_paint_contrast_pads_in_light_and_dark_themes() {
    // Cyan swatch (`&H00FFFF00`, lum=178) on Light theme must receive a dark contrast pad;
    // Black swatch (`&H00000000`, lum=0) on Dark theme must receive a light contrast pad.
    let ass = "\
[Script Info]
ScriptType: v4.00+

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFF00,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,2,2,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.00,0:00:02.00,Default,,0,0,0,,Cyan & Black
";
    let script = ass_core::parse_ass(ass).value;
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let cat = Catalog::for_locale(Locale::En);
    let tc = default_fallback_timecodes();

    let run_shapes = |spec: ThemeSpec, doc: &mut DocumentController| -> Vec<egui::Shape> {
        let pal = theme::palette(spec);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let mut st = EditBoxState::default();
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(720.0, 260.0))),
                ..Default::default()
            },
            |ui| {
                show_edit_box(ui, doc, &mut st, Some(&tc), &pal, &cat);
            },
        );
        out.textures_delta.clear();
        out.shapes.into_iter().map(|cs| cs.shape).collect()
    };

    let light_shapes = run_shapes(ThemeSpec::Light, &mut doc);
    assert!(
        light_shapes
            .iter()
            .any(|s| matches!(s, egui::Shape::Rect(r) if r.fill == Color32::from_rgb(24, 28, 34))),
        "BUG-S2-2: bright cyan AB swatch in Light theme must paint dark contrast pad"
    );

    let dark_shapes = run_shapes(ThemeSpec::Dark, &mut doc);
    assert!(
        dark_shapes.iter().any(
            |s| matches!(s, egui::Shape::Rect(r) if r.fill == Color32::from_rgb(236, 238, 242))
        ),
        "BUG-S1-2: black AB swatch in Dark theme must paint light contrast pad"
    );
}

#[test]
fn opus_06_multiselect_zero_and_focus_repaint() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Multi-select (0, 5) typing "0" commits 0 across ALL selected rows; focusing requests repaint.
    let mut s1 = ScriptFile::new_default();
    let mut e0 = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "Row 0");
    e0.set_layer(0);
    e0.set_margin_l(0);
    let mut e1 = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Row 1");
    e1.set_layer(5);
    e1.set_margin_l(5);
    s1.ensure_events_section_mut().push_event(e0);
    s1.ensure_events_section_mut().push_event(e1);
    let mut doc1 = DocumentController::new(s1);
    doc1.set_selection(Some(0), &[0, 1]);

    let shared1 = Rc::new(RefCell::new((doc1, EditBoxState::default(), false)));
    let shared1_ui = Rc::clone(&shared1);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let mut h1 = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared1_ui.borrow_mut();
            let (ref mut d, ref mut st, ref mut had_repaint) = *g;
            let _ = show_edit_box(ui, d, st, None, &pal, &cat);
            if ui.ctx().has_requested_repaint() {
                *had_repaint = true;
            }
        });
    h1.run();
    shared1.borrow_mut().2 = false;
    h1.get_by_label("Layer").focus();
    h1.run();
    assert_eq!(shared1.borrow().1.layer_buf, "");
    assert!(
        shared1.borrow().2,
        "Opus #6: clearing '0' on focus must call ctx.request_repaint()"
    );
    h1.get_by_label("Layer").type_text("0");
    h1.key_press(Key::Enter);
    h1.run();
    {
        let g = shared1.borrow();
        let sec = g.0.script().events_section().expect("events");
        assert_eq!(sec.get_event(0).expect("e0").layer(), 0);
        assert_eq!(
            sec.get_event(1).expect("e1").layer(),
            0,
            "Opus #6: typing '0' on multi-select (0, 5) must set all selected lines to 0"
        );
    }

    h1.get_by_label("Left margin").focus();
    h1.run();
    h1.get_by_label("Left margin").type_text("0");
    h1.key_press(Key::Enter);
    h1.run();
    let g = shared1.borrow();
    let sec = g.0.script().events_section().expect("events");
    assert_eq!(sec.get_event(0).expect("e0").margin_l(), 0);
    assert_eq!(sec.get_event(1).expect("e1").margin_l(), 0);
}

#[test]
fn opus_06_backspace_defers_zero_and_coalesces_undo() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Multi-select (3, 5) Backspace preserves row 1 = 5 until digits typed; "12" creates 1 Undo step!
    let mut s2 = ScriptFile::new_default();
    let mut m0 = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), "M0");
    m0.set_layer(3);
    let mut m1 = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "M1");
    m1.set_layer(5);
    s2.ensure_events_section_mut().push_event(m0);
    s2.ensure_events_section_mut().push_event(m1);
    let mut doc2 = DocumentController::new(s2);
    doc2.set_selection(Some(0), &[0, 1]);
    let shared2 = Rc::new(RefCell::new((doc2, EditBoxState::default())));
    let shared2_ui = Rc::clone(&shared2);
    let pal2 = theme::palette(ThemeSpec::Dark);
    let cat2 = Catalog::for_locale(Locale::En);
    let mut h2 = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared2_ui.borrow_mut();
            let (ref mut d, ref mut st) = *g;
            let _ = show_edit_box(ui, d, st, None, &pal2, &cat2);
        });
    h2.run();
    h2.get_by_label("Layer").focus();
    h2.run();
    h2.key_press(Key::End);
    h2.key_press(Key::Backspace);
    h2.run();
    {
        let g = shared2.borrow();
        let sec = g.0.script().events_section().expect("events");
        assert_eq!(g.1.layer_buf, "");
        assert_eq!(sec.get_event(1).expect("e1").layer(), 5);
        assert!(
            !g.0.can_undo(),
            "empty intermediate Backspace must create 0 undo entries"
        );
    }
    h2.get_by_label("Layer").type_text("1");
    h2.run();
    h2.get_by_label("Layer").type_text("2");
    h2.run();
    h2.key_press(Key::Enter);
    h2.run();
    let mut g = shared2.borrow_mut();
    let sec = g.0.script().events_section().expect("events");
    assert_eq!(sec.get_event(0).expect("e0").layer(), 12);
    assert_eq!(sec.get_event(1).expect("e1").layer(), 12);
    assert!(g.0.undo().is_ok());
    let sec_after = g.0.script().events_section().expect("events");
    assert_eq!(sec_after.get_event(0).expect("e0").layer(), 3);
    assert_eq!(sec_after.get_event(1).expect("e1").layer(), 5);
    assert!(
        !g.0.can_undo(),
        "Opus #6: multi-digit Layer edit must coalesce into exactly 1 Undo step"
    );
}

#[test]
fn opus_13_editbox_font_size_change_refreshes_cached_galley_immediately() {
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Resize font immediate",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut st = EditBoxState::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));

    let run_size = |edit_sz: f32, d: &mut DocumentController, s: &mut EditBoxState| -> f32 {
        let fonts = ui_theme::FontConfig {
            edit_box_size: edit_sz,
            ..ui_theme::FontConfig::default()
        };
        let style = ui_theme::build_style(&pal, false, &fonts);
        ctx.set_global_style(style);
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(760.0, 260.0))),
                ..Default::default()
            },
            |ui| {
                let _ = show_edit_box(ui, d, s, None, &pal, &cat);
            },
        );
        out.textures_delta.clear();
        let mut found_h = 0.0_f32;
        for g in ui_theme::galley_check::text_galleys(&out.shapes) {
            if g.job.text == "Resize font immediate" {
                found_h = g.size().y;
            }
        }
        found_h
    };

    let h1 = run_size(13.0, &mut doc, &mut st);
    let h2 = run_size(22.0, &mut doc, &mut st);
    assert!(
        h2 > h1 + 3.0,
        "Opus #13: changing edit_box_font_size 13->22 must immediately grow galley height (h1={h1}, h2={h2})"
    );
}

#[test]
fn opus_35_frame_mode_fps_switch_and_vfr_timecodes() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Switching video FPS / VFR timecodes refreshes cached frame buffers and avoids stale blur overwrite.
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(1_000),
            AssTime::from_cs(1_200),
            "FPS switch line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let st = EditBoxState {
        frame_mode: true,
        ..EditBoxState::default()
    };
    let tc_24 = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let tc_60 = Timecodes::from_cfr(60, 1).expect("60");
    let tc_vfr = Timecodes::from_vfr_ms(vec![0, 500, 1_000, 1_500, 2_000, 2_500]).expect("vfr");
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let shared = Rc::new(RefCell::new((doc, st, Some(tc_24))));
    let shared_ui = Rc::clone(&shared);
    let mut h = Harness::builder()
        .with_size(Vec2::new(760.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut d, ref mut s, ref tc_opt) = *g;
            let _ = show_edit_box(ui, d, s, tc_opt.as_ref(), &pal, &cat);
        });
    h.run();
    assert_eq!(shared.borrow().1.start_buf, "240");

    // Switch to 60 fps WITHOUT manual invalidate_cache()!
    shared.borrow_mut().2 = Some(tc_60);
    h.run();
    assert_eq!(shared.borrow().1.start_buf, "600");

    // Focus Start and blur without editing -> ev0.start() MUST stay 0:00:10.00!
    h.get_by_label("Start").focus();
    h.run();
    h.get_by_label("End").focus();
    h.run();
    assert_eq!(
        shared
            .borrow()
            .0
            .script()
            .events_section()
            .and_then(|s| s.get_event(0))
            .expect("ev0")
            .start(),
        AssTime::from_cs(1_000)
    );

    // Switch to VFR timecodes -> Start=1000 cs (10s) uses VFR timestamps cleanly.
    shared.borrow_mut().2 = Some(tc_vfr.clone());
    h.run();
    let expected_vfr_start = tc_vfr.time_cs_to_frame(1_000, TimeType::Start).to_string();
    assert_eq!(shared.borrow().1.start_buf, expected_vfr_start);
}

#[test]
fn opus_35_frame_mode_symmetric_clamp() {
    // 10..20 setting Start=50 produces 50..50 (Duration = 1);
    // 50..60 setting End=20 produces 20..20 (Duration = 1).
    let tc_24 = Timecodes::from_cfr(24_000, 1_001).expect("23.976");
    let mut s_clamp = ScriptFile::new_default();
    let sec = s_clamp.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(tc_24.frame_to_time_cs(10, TimeType::Start)),
        AssTime::from_cs(tc_24.frame_to_time_cs(20, TimeType::End)),
        "Clamp start",
    ));
    sec.push_event(AssEvent::dialogue(
        AssTime::from_cs(tc_24.frame_to_time_cs(50, TimeType::Start)),
        AssTime::from_cs(tc_24.frame_to_time_cs(60, TimeType::End)),
        "Clamp end",
    ));
    let mut doc_c = DocumentController::new(s_clamp);
    doc_c.set_selection(Some(0), &[0]);
    let mut st_c = EditBoxState {
        frame_mode: true,
        ..EditBoxState::default()
    };
    st_c.sync_active_line(&doc_c, Some(&tc_24));
    st_c.start_buf = "50".to_owned();
    let ev0 = doc_c
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0")
        .clone();
    assert!(commit_time_field(
        &mut doc_c,
        &mut st_c,
        0,
        &ev0,
        TimeFieldKind::Start,
        Some(&tc_24),
    ));
    assert_eq!(st_c.start_buf, "50");
    assert_eq!(st_c.end_buf, "50");
    assert_eq!(st_c.dur_buf, "1");

    doc_c.set_selection(Some(1), &[1]);
    st_c.sync_active_line(&doc_c, Some(&tc_24));
    st_c.end_buf = "20".to_owned();
    let ev1 = doc_c
        .script()
        .events_section()
        .and_then(|s| s.get_event(1))
        .expect("ev1")
        .clone();
    assert!(commit_time_field(
        &mut doc_c,
        &mut st_c,
        1,
        &ev1,
        TimeFieldKind::End,
        Some(&tc_24),
    ));
    assert_eq!(st_c.start_buf, "20");
    assert_eq!(st_c.end_buf, "20");
    assert_eq!(st_c.dur_buf, "1");
}

#[test]
fn w18_ui_editbox_cyber_hud_tiers_and_dialogs_unclipped() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Cyber HUD EditBox",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut h = egui_kittest::Harness::builder()
        .with_size(Vec2::new(1280.0, 720.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let edit_rect = Rect::from_min_max(Pos2::new(620.0, 260.0), Pos2::new(1272.0, 460.0));
            ui.scope_builder(egui::UiBuilder::new().max_rect(edit_rect), |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut d, ref mut st) = *g;
                let _ = show_edit_box(ui, d, st, None, &pal, &cat);
            });
        });
    h.run();

    // Font dialog footer buttons must fit completely inside dialog rect.
    h.get_by_label("Font").click();
    h.run();
    for _ in 0..12 {
        h.run();
    }
    let font_rect = shared.borrow().1.font_dialog_rect().expect("font rect");
    let ok_font = h.get_by_label("OK").rect();
    assert!(
        ok_font.bottom() <= font_rect.bottom() + 0.5 && ok_font.right() <= font_rect.right() + 0.5,
        "Font dialog footer OK button clipped: ok={ok_font:?}, dlg={font_rect:?}"
    );
    h.get_by_label("Cancel").click();
    h.run();

    // Select Color dialog footer buttons must fit completely inside dialog rect.
    h.get_by_label("Primary colour (\\1c)").click();
    h.run();
    for _ in 0..12 {
        h.run();
    }
    let color_rect = shared.borrow().1.color_dialog_rect().expect("color rect");
    let help_btn = h.get_by_label("Help").rect();
    assert!(
        help_btn.bottom() <= color_rect.bottom() + 0.5
            && help_btn.right() <= color_rect.right() + 0.5,
        "Select Color dialog footer Help button clipped: help={help_btn:?}, dlg={color_rect:?}"
    );
}

fn w23_make_doc_for_ui03_cache_test(
    bold: i32,
    primary_colour: &str,
    line0_text: &str,
    actor: &str,
    effect: &str,
) -> DocumentController {
    let mut script = ScriptFile::new_default();
    let st = script
        .ensure_styles_section_mut()
        .get_style_mut(0)
        .expect("default style");
    st.set_bold(bold);
    st.set_primary_colour(primary_colour);

    let sec = script.ensure_events_section_mut();
    sec.push_event(AssEvent::dialogue(
        AssTime::ZERO,
        AssTime::from_cs(200),
        line0_text,
    ));
    let mut ev1 = AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Aux");
    ev1.set_name(actor.to_owned());
    ev1.set_effect(effect.to_owned());
    sec.push_event(ev1);
    DocumentController::new(script)
}

fn w23_shape_has_rect_fill(s: &egui::epaint::Shape, target: Rect, fill: Color32) -> bool {
    match s {
        egui::epaint::Shape::Rect(r) => r.fill == fill && r.rect.contains(target.center()),
        egui::epaint::Shape::Vec(v) => v.iter().any(|c| w23_shape_has_rect_fill(c, target, fill)),
        _ => false,
    }
}

#[test]
fn w23_ui03_editbox_styles_vis_cps_biu_and_swatches_follow_doc_instance() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let doc_a = w23_make_doc_for_ui03_cache_test(
        0,
        "&H000000FF",
        "Four",
        "ActorFromDocA",
        "EffectFromDocA",
    );
    let doc_b = w23_make_doc_for_ui03_cache_test(
        -1,
        "&H00FF0000",
        "NineChars",
        "ActorFromDocB",
        "EffectFromDocB",
    );
    assert_ne!(doc_a.instance_id(), doc_b.instance_id());
    assert_eq!(doc_a.revision(), doc_b.revision());
    assert_eq!(doc_a.non_text_revision(), doc_b.non_text_revision());

    let shared = Rc::new(RefCell::new((doc_a, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Dark);
    let pal_ui = pal.clone();
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(760.0, 280.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal_ui, &cat);
        });
    harness.run();
    assert_eq!(shared.borrow().1.max_len_buf, "4");
    assert_eq!(
        shared.borrow().1.colour_swatches[0],
        Color32::from_rgb(255, 0, 0)
    );

    // Replace DocumentController in place (reusing &doc.script() address with same rev=0).
    shared.borrow_mut().0 = doc_b;
    harness.run();

    assert_eq!(
        shared.borrow().1.max_len_buf,
        "9",
        "VisCpsCache must invalidate when doc instance changes at matching rev/line/dur"
    );

    let bold_rect = harness.get_by_label("Bold").rect();
    let sel_fill = rgba(pal.selection_bg);
    let bold_highlighted = harness
        .output()
        .shapes
        .iter()
        .any(|cs| w23_shape_has_rect_fill(&cs.shape, bold_rect, sel_fill));
    assert!(
        bold_highlighted,
        "BIU cache must refresh for Doc B's bold Default style instead of reusing Doc A's cache"
    );

    // CachedStyles must reflect Doc B (bold = -1), so clicking Bold inserts \b0 (not \b1).
    harness.get_by_label("Bold").click();
    harness.run();
    assert!(
        shared.borrow().1.text_buf.contains(r"\b0"),
        "CachedStyles must serve Doc B's bold style; got {:?}",
        shared.borrow().1.text_buf
    );

    // Replacing with a 0-style document must reset colour swatches instead of leaking Doc B's blue.
    let mut script_c = ScriptFile::new_default();
    let style_count = script_c.ensure_styles_section_mut().style_count();
    for _ in 0..style_count {
        let _ = script_c.ensure_styles_section_mut().remove_style(0);
    }
    script_c
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "No styles",
        ));
    shared.borrow_mut().0 = DocumentController::new(script_c);
    harness.run();
    assert_eq!(
        shared.borrow().1.colour_swatches,
        DEFAULT_COLOUR_SWATCHES,
        "colour swatches must reset to defaults when new doc has no styles"
    );
}

#[test]
fn w23_ui03_editbox_actor_effect_suggestions_follow_doc_instance() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let doc_a = w23_make_doc_for_ui03_cache_test(
        0,
        "&H000000FF",
        "LineA",
        "ActorFromDocA",
        "EffectFromDocA",
    );
    let doc_b = w23_make_doc_for_ui03_cache_test(
        0,
        "&H00FF0000",
        "LineB",
        "ActorFromDocB",
        "EffectFromDocB",
    );
    let shared = Rc::new(RefCell::new((doc_a, EditBoxState::default())));
    let pal = theme::palette(ThemeSpec::Dark);
    let pal_ui = pal.clone();
    let cat = Catalog::for_locale(Locale::En);
    let shared_ui = Rc::clone(&shared);
    let mut harness = Harness::builder()
        .with_size(Vec2::new(760.0, 280.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal_ui, &cat);
        });
    harness.run();

    for (idx, expected) in [(1, "ActorFromDocA"), (2, "EffectFromDocA")] {
        harness
            .query_all_by_role(egui::accesskit::Role::ComboBox)
            .nth(idx)
            .expect("combo box")
            .click();
        harness.run();
        assert!(harness.query_by_label(expected).is_some());
        harness.key_press(egui::Key::Escape);
        harness.run();
    }

    shared.borrow_mut().0 = doc_b;
    harness.run();

    for (idx, expected, stale) in [
        (1, "ActorFromDocB", "ActorFromDocA"),
        (2, "EffectFromDocB", "EffectFromDocA"),
    ] {
        harness
            .query_all_by_role(egui::accesskit::Role::ComboBox)
            .nth(idx)
            .expect("combo box")
            .click();
        harness.run();
        assert!(
            harness.query_by_label(expected).is_some() && harness.query_by_label(stale).is_none(),
            "suggestion combo {idx} must key on doc instance ID, not script pointer address"
        );
        harness.key_press(egui::Key::Escape);
        harness.run();
    }
}

#[test]
fn w24_n1_ctrl_u_in_focused_subtitle_text_does_not_wipe_selected_text() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "First gap line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // Focus Subtitle Text and select all ("First gap line").
    h.get_by_label("Subtitle Text").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();

    // Simulate `Ctrl+B` -> `Ctrl+I` -> `Ctrl+U` where global shortcut queues `edit/style/underline`
    // while `Key::U + CTRL` is present in raw input during `show_edit_box`.
    for is_bold in [true, false] {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let styles: Vec<ass_core::AssStyle> = doc.script().styles().cloned().collect();
        let sel =
            TextSelection::clamped(st.last_sel_start_byte, st.last_sel_end_byte, &st.text_buf);
        let res = if is_bold {
            toggle_bold(&st.text_buf, sel, &st.style_buf, &styles)
        } else {
            toggle_italic(&st.text_buf, sel, &st.style_buf, &styles)
        };
        let _ = doc.amend_text(0, "style", &res.text);
        st.last_sel_start_byte = res.selection.start;
        st.last_sel_end_byte = res.selection.end;
        st.invalidate_cache();
        drop(g);
        h.run();
    }
    assert_eq!(
        shared.borrow().1.text_buf,
        r"{\b1\i1}First gap line{\b0\i0}"
    );

    // Press Ctrl+U while Subtitle Text has focus, then apply toggle_underline (host sequence).
    h.key_press_modifiers(egui::Modifiers::CTRL, egui::Key::U);
    h.run();
    assert_eq!(
        shared.borrow().1.text_buf,
        r"{\b1\i1}First gap line{\b0\i0}",
        "N1: egui TextEdit must NOT wipe text before cursor when Ctrl+U is pressed"
    );
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let styles: Vec<ass_core::AssStyle> = doc.script().styles().cloned().collect();
        let sel =
            TextSelection::clamped(st.last_sel_start_byte, st.last_sel_end_byte, &st.text_buf);
        let res = toggle_underline(&st.text_buf, sel, &st.style_buf, &styles);
        let _ = doc.amend_text(0, "underline", &res.text);
        st.last_sel_start_byte = res.selection.start;
        st.last_sel_end_byte = res.selection.end;
        st.invalidate_cache();
    }
    h.run();
    assert_eq!(
        shared.borrow().1.text_buf,
        r"{\b1\i1\u1}First gap line{\b0\i0\u0}"
    );

    // Other destructive Emacs-style Ctrl keys (Ctrl+H / Ctrl+K / Ctrl+W) must also leave text intact.
    for key in [egui::Key::H, egui::Key::K, egui::Key::W] {
        h.key_press_modifiers(egui::Modifiers::CTRL, key);
        h.run();
        assert_eq!(
            shared.borrow().1.text_buf,
            r"{\b1\i1\u1}First gap line{\b0\i0\u0}",
            "Ctrl+{key:?} must not trigger destructive readline deletion in Subtitle Text"
        );
    }

    // Toolbar buttons B -> I -> U on clean line after Ctrl+A also stack cleanly preserving selection.
    w24_n1_assert_toolbar_biu(&mut h, &shared);
}

fn w24_n1_assert_toolbar_biu(
    h: &mut Harness<'_>,
    shared: &std::rc::Rc<std::cell::RefCell<(DocumentController, EditBoxState)>>,
) {
    use egui_kittest::kittest::Queryable as _;
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let _ = doc.amend_text(0, "reset", "First gap line");
        st.invalidate_cache();
        st.sync_active_line(doc, None);
    }
    h.run();
    h.get_by_label("Subtitle Text").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Bold").click();
    h.run();
    h.get_by_label("Italic").click();
    h.run();
    h.get_by_label("Underline").click();
    h.run();
    assert_eq!(
        shared.borrow().1.text_buf,
        r"{\b1\i1\u1}First gap line{\b0\i0\u0}"
    );
}

#[test]
fn w24_c1_e2_narrow_viewport_second_sub_wrap_and_editbox_row3_and_scroll() {
    for locale in [Locale::En, Locale::Vi] {
        w24_e2_assert_second_sub_action_bar_wraps(locale);
    }

    // EditBox Row 3 width must contribute to `min_panel_w`, and tight height keeps Subtitle Text reachable/visible.
    w24_c1_assert_editbox_row3_min_width_and_tight_scroll();
}

fn w24_e2_assert_second_sub_action_bar_wraps(locale: Locale) {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};

    let mut sec_script = ScriptFile::new_default();
    sec_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Second subtitle text",
        ));
    let mut sec = second_sub::SecondSubController::from_script(
        sec_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );
    sec.doc.set_selection(Some(0), &[0]);
    sec.mode = second_sub::SecondSubMode::Editable;
    let mut main_script = ScriptFile::new_default();
    main_script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Main text",
        ));
    let mut main_doc = DocumentController::new(main_script);
    main_doc.set_selection(Some(0), &[0]);
    let mut panel_state = SecondSubPanelState::default();
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(locale);
    let main_non_text_rev = main_doc.non_text_revision();
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut fonts_set = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(360.0, 220.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !fonts_set {
                ui.ctx().set_fonts(fonts.clone());
                fonts_set = true;
            }
            let _ = show_second_sub_panel_localized(
                ui,
                main_doc.script(),
                Some(0),
                main_non_text_rev,
                &sec,
                &mut panel_state,
                &pal,
                &cat,
            );
        });
    h.run();
    for btn in h.query_all_by_role(egui::accesskit::Role::Button) {
        let r = btn.rect();
        assert!(
            r.max.x <= 360.0 - 2.0,
            "E2 ({locale:?}): SecondSubPanel button {:?} overflows narrow right edge: max.x={}",
            btn.accesskit_node().label(),
            r.max.x
        );
    }
}

fn w24_c1_assert_editbox_row3_min_width_and_tight_scroll() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Narrow layout test",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let mut h_narrow = Harness::builder()
        .with_size(Vec2::new(500.0, 145.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h_narrow.run();

    let sub_rect = h_narrow.get_by_label("Subtitle Text").rect();
    assert!(
        sub_rect.height() >= 20.0 && sub_rect.min.y < 145.0,
        "C1: Subtitle Text must remain visible/reachable even at tight 145px panel height, got {sub_rect:?}"
    );
    let show_orig_rect = h_narrow.get_by_label("Show Original").rect();
    assert!(
        shared.borrow().1.row_fit.min_panel_w >= show_orig_rect.width(),
        "min_panel_w must reflect Row 3 too"
    );
    // At exact reported min_panel_w, Show Original checkbox must NOT clip past right edge.
    let target_w = shared.borrow().1.row_fit.min_panel_w.max(520.0);
    let shared2 = Rc::clone(&shared);
    let pal2 = theme::palette(ThemeSpec::Light);
    let cat2 = Catalog::for_locale(Locale::En);
    let mut h_fit = Harness::builder()
        .with_size(Vec2::new(target_w, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared2.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal2, &cat2);
        });
    h_fit.run();
    let orig_r = h_fit.get_by_label("Show Original").rect();
    assert!(
        orig_r.max.x <= target_w + 0.5,
        "C1: Show Original clipped past reported min_panel_w={target_w}: max.x={}",
        orig_r.max.x
    );
}

#[test]
fn w24_h1_5_overwrite_timebox_ctrl_a_digit_backspace_selection_and_paste() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    // Kittest Ctrl+A + digit / Backspace in overwrite Start timebox.
    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let st = EditBoxState {
        overwrite_time_boxes: true,
        ..Default::default()
    };
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();
    assert_eq!(shared.borrow().1.start_buf, "0:00:01.00");

    // Ctrl+A + '1' must cleanly overwrite starting from hours instead of corrupting format.
    h.get_by_label("Start").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Start").type_text("1");
    h.run();
    assert_eq!(
        shared.borrow().1.start_buf,
        "1:00:00.00",
        "H1: Ctrl+A + '1' in overwrite TimeBox must overwrite slot 0 cleanly"
    );

    // Ctrl+A + Backspace must reset cleanly to 0:00:00.00.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.key_press(egui::Key::Backspace);
    h.run();
    assert_eq!(
        shared.borrow().1.start_buf,
        "0:00:00.00",
        "H1: Ctrl+A + Backspace in overwrite TimeBox must reset digits cleanly"
    );

    // Valid paste replaces whole field cleanly.
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.input_mut()
        .events
        .push(egui::Event::Paste("0:01:23.45".to_owned()));
    h.run();
    assert_eq!(
        shared.borrow().1.start_buf,
        "0:01:23.45",
        "H1: pasting valid ASS timestamp must be accepted"
    );

    // Multi-char partial selection replace & invalid edit rejection.
    let mut partial = "0:01:23.45".to_owned();
    partial.replace_range(2..7, "5");
    let cpos = apply_time_overwrite_edit_with_selection("0:01:23.45", &mut partial, Some((2, 7)));
    assert_eq!(partial, "0:50:00.45");
    assert_eq!(cpos, Some(3));
    let mut tail_sel = "0:01:23.45".to_owned();
    tail_sel.replace_range(2..10, "5");
    let cpos2 =
        apply_time_overwrite_edit_with_selection("0:01:23.45", &mut tail_sel, Some((2, 10)));
    assert_eq!(tail_sel, "0:50:00.00");
    assert_eq!(cpos2, Some(3));
    let mut bad_paste = "invalid".to_owned();
    let cpos_bad =
        apply_time_overwrite_edit_with_selection("0:01:23.45", &mut bad_paste, Some((0, 10)));
    assert_eq!(cpos_bad, Some(0));
    assert_eq!(bad_paste, "0:01:23.45");
}

#[test]
fn w24_c4_undo_clears_dirty_time_and_numeric_flags() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "First",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    commit_field_for_selection(&mut doc, 0, "seed", |ev| {
        ev.set_start(AssTime::from_cs(200));
    });
    let tc = Timecodes::from_cfr(25, 1).expect("tc");
    let tc_ui = tc.clone();
    let st = EditBoxState {
        overwrite_time_boxes: false,
        frame_mode: true,
        ..Default::default()
    };
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, Some(&tc_ui), &pal, &cat);
        });
    h.run();

    // Edit Start frame while focused so dirty_time_field stays active until Enter/blur.
    h.get_by_label("Start").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Start").type_text("250");
    h.run();
    assert!(shared.borrow().1.has_pending_time_edit());

    // Direct helper check: clear_pending_input_flags clears dirty time & focus flags immediately.
    {
        let mut g = shared.borrow_mut();
        g.1.clear_pending_input_flags();
        assert!(!g.1.has_pending_time_edit());
    }
    h.get_by_label("Start").focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.get_by_label("Start").type_text("125");
    h.run();
    assert!(shared.borrow().1.has_pending_time_edit());

    // Simulate host Ctrl+Z external undo + invalidation while still on line 0.
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let _ = doc.undo();
        st.invalidate_if_external_commit(doc);
        st.invalidate_cache();
        st.sync_active_line(doc, Some(&tc));
    }
    assert!(
        !shared.borrow().1.has_pending_time_edit(),
        "C4: external undo invalidation must clear stale dirty_time_field"
    );

    // Move focus away; undone start time (100cs) MUST NOT be overwritten by stale draft.
    h.get_by_label("Subtitle Text").focus();
    h.run();
    let ev0_start = shared
        .borrow()
        .0
        .script()
        .events_section()
        .and_then(|s| s.get_event(0))
        .expect("ev0")
        .start();
    assert_eq!(ev0_start, AssTime::from_cs(100));
}

#[test]
fn w24_m2_e3_show_original_commits_edits_and_refreshes_on_undo() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Original line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let st = EditBoxState {
        show_original: true,
        ..Default::default()
    };
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // 1. Buffering an edit while Show Original is checked MUST still commit via `commit_pending_editbox_buffers`.
    h.get_by_label("Subtitle Text").focus();
    h.run();
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        st.text_buf = "Original line changed".to_owned();
        assert!(commit_pending_editbox_buffers(st, doc, 0, None));
        assert_eq!(
            doc.effective_event_text(0),
            Some("Original line changed"),
            "M2: Show Original must not suppress committing Subtitle Text edits"
        );
        let _ = doc.flush_amend();
        // Reload line via sync_active_line as if returning to row 0: original_snapshot becomes "Original line changed".
        st.active_line = Some(99);
        st.sync_active_line(doc, None);
        assert_eq!(st.original_snapshot, "Original line changed");

        // Same-line Undo externally back to "Original line": Show Original snapshot must refresh!
        let _ = doc.undo();
        st.invalidate_if_external_commit(doc);
        st.invalidate_cache();
        st.sync_active_line(doc, None);
        assert_eq!(st.text_buf, "Original line");
        assert_eq!(
            st.original_snapshot, "Original line",
            "E3: Show Original preview must refresh after same-line Undo"
        );
        st.refresh_original_snapshot("Manual refresh");
        assert_eq!(st.original_snapshot, "Manual refresh");
    }
}

#[test]
fn w24_e1_unmapped_active_line_none_renders_disabled_empty_controls() {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    let mut ev0 = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Row 0 leak");
    ev0.set_name_str("Speaker0");
    script.ensure_events_section_mut().push_event(ev0);
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();
    assert_eq!(shared.borrow().1.text_buf, "Row 0 leak");

    // Unmap target row (`active_line == None`).
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        doc.set_selection(None, &[]);
        st.sync_active_line(doc, None);
    }
    h.run();

    assert_eq!(shared.borrow().1.text_buf, "");
    assert_eq!(shared.borrow().1.actor_buf, "");
    let sub = h.query_by_label("Subtitle Text");
    assert!(
        sub.is_some(),
        "E1: EditBox must render disabled empty controls when active_line is None instead of vanishing or showing stale data"
    );
    assert!(sub.expect("sub").accesskit_node().is_disabled());

    // Explicit `target_row_unmapped = true` also clears & disables even when doc still points at row 0.
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        doc.set_selection(Some(0), &[0]);
        st.sync_active_line(doc, None);
    }
    h.run();
    assert_eq!(shared.borrow().1.text_buf, "Row 0 leak");
    shared.borrow_mut().1.target_row_unmapped = true;
    h.run();
    assert_eq!(shared.borrow().1.text_buf, "");
    assert_eq!(shared.borrow().1.actor_buf, "");
    assert!(
        h.get_by_label("Subtitle Text")
            .accesskit_node()
            .is_disabled()
    );
    shared.borrow_mut().1.target_row_unmapped = false;
    h.run();
    assert_eq!(shared.borrow().1.text_buf, "Row 0 leak");
    assert!(
        !h.get_by_label("Subtitle Text")
            .accesskit_node()
            .is_disabled()
    );
}

#[test]
fn w24_e4_actor_and_effect_dropdown_list_all_distinct_values() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for (actor, effect, text) in [
        ("Bob", "Kara", "Line 0"),
        ("Alice", "Scroll", "Line 1"),
        ("Narrator", "", "Line 2"),
    ] {
        let mut ev = AssEvent::dialogue(AssTime::ZERO, AssTime::from_cs(200), text);
        ev.set_name_str(actor);
        ev.set_effect_str(effect);
        sec.push_event(ev);
    }
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 340.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // Open Actor dropdown even though active line already has actor "Bob".
    h.query_all_by_role(egui::accesskit::Role::ComboBox)
        .nth(1)
        .expect("actor combo")
        .click();
    h.run();
    for actor in ["Alice", "Bob", "Narrator"] {
        assert!(
            h.query_by_label(actor).is_some(),
            "E4: Actor dropdown must list all distinct script actors including {actor:?}"
        );
    }
    h.key_press(egui::Key::Escape);
    h.run();

    // Open Effect dropdown even though active line already has effect "Kara".
    h.query_all_by_role(egui::accesskit::Role::ComboBox)
        .nth(2)
        .expect("effect combo")
        .click();
    h.run();
    for effect in ["Kara", "Scroll"] {
        assert!(
            h.query_by_label(effect).is_some(),
            "E4: Effect dropdown must list all distinct script effects including {effect:?}"
        );
    }
}

#[test]
fn w24_e7_four_ab_buttons_reflect_override_colors_at_caret() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    for spec in [ThemeSpec::Dark, ThemeSpec::Light] {
        let mut script = ScriptFile::new_default();
        let style = script
            .ensure_styles_section_mut()
            .get_style_mut(0)
            .expect("default style");
        // Green secondary & yellow back in ASS &HAABBGGRR.
        style.set_primary_colour("&H00FFFFFF");
        style.set_secondary_colour("&H0000FF00");
        style.set_outline_colour("&H00000000");
        style.set_back_colour("&H00FFFF00");
        let line = r"{\c&H00FF00FF&\3c&H00123456&}Hello";
        script
            .ensure_events_section_mut()
            .push_event(AssEvent::dialogue(
                AssTime::ZERO,
                AssTime::from_cs(200),
                line,
            ));

        let mut doc = DocumentController::new(script);
        doc.set_selection(Some(0), &[0]);
        let st = EditBoxState::default();
        let shared = Rc::new(RefCell::new((doc, st)));
        let shared_ui = Rc::clone(&shared);
        let pal = theme::palette(spec);
        let cat = Catalog::for_locale(Locale::En);
        let mut h = Harness::builder()
            .with_size(Vec2::new(780.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                let mut g = shared_ui.borrow_mut();
                let (ref mut doc, ref mut st) = *g;
                let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
            });
        h.run();

        // Move caret to end of `Hello` inside focused `Subtitle Text` so overrides before caret apply.
        h.get_by_label("Subtitle Text").focus();
        h.run();
        h.key_press(egui::Key::End);
        h.run();

        let swatches = shared.borrow().1.colour_swatches;
        assert_eq!(
            swatches[0],
            Color32::from_rgb(0xFF, 0x00, 0xFF),
            "E7 ({spec:?}): Primary AB must reflect active \\c&H00FF00FF& override"
        );
        assert_eq!(
            swatches[1],
            Color32::from_rgb(0x00, 0xFF, 0x00),
            "E7 ({spec:?}): Secondary AB must reflect style SecondaryColour"
        );
        assert_eq!(
            swatches[2],
            Color32::from_rgb(0x56, 0x34, 0x12),
            "E7 ({spec:?}): Outline AB must reflect active \\3c&H00123456& override"
        );
        assert_eq!(
            swatches[3],
            Color32::from_rgb(0x00, 0xFF, 0xFF),
            "E7 ({spec:?}): Shadow AB must reflect style BackColour"
        );

        let pri_rect = h.get_by_label("Primary colour (\\1c)").rect();
        let has_fill = h
            .output()
            .shapes
            .iter()
            .any(|cs| w23_shape_has_rect_fill(&cs.shape, pri_rect, swatches[0]));
        assert!(
            has_fill,
            "E7 ({spec:?}): Primary AB button must paint its swatch color fill ({:?})",
            swatches[0]
        );
    }
}

#[test]
fn w24_e8_m3_context_menu_undo_redo_and_break_coalescing() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Hello wrld",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let st = EditBoxState {
        spellcheck_enabled: true,
        spell_errors: vec![SpellErrorInfo {
            start: 6,
            end: 10,
            word: "wrld".to_owned(),
            suggestions: vec!["world".to_owned()],
            soft: false,
        }],
        spell_errors_key: Some((0, spell_text_hash("Hello wrld"))),
        ..Default::default()
    };
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // Right-click Subtitle Text and check Undo & Redo context menu items exist.
    h.get_by_label("Subtitle Text").click_secondary();
    h.run();
    assert!(
        h.query_by_label("Undo").is_some(),
        "E8: Subtitle Text context menu must expose localized Undo"
    );
    assert!(
        h.query_by_label("Redo").is_some(),
        "E8: Subtitle Text context menu must expose localized Redo"
    );
    h.key_press(egui::Key::Escape);
    h.run();

    // Coalesced typing amend followed by spellcheck replacement must split into 2 Undo steps (`break_coalescing`).
    {
        let mut g = shared.borrow_mut();
        let (ref mut doc, ref mut st) = *g;
        let _ = doc.amend_text(0, "typing", "wrld valid!");
        st.spell_errors = vec![SpellErrorInfo {
            start: 0,
            end: 4,
            word: "wrld".to_owned(),
            suggestions: vec!["world".to_owned()],
            soft: false,
        }];
        st.spell_errors_key = Some((0, spell_text_hash("wrld valid!")));
        st.sync_active_line(doc, None);
    }
    h.run();

    // Trigger spellcheck popup right over `"wrld"` -> replace -> context Undo/Redo.
    w24_e8_assert_spell_replace_and_undo_redo(&mut h, &shared);
}

fn w24_e8_assert_spell_replace_and_undo_redo(
    h: &mut Harness<'_>,
    shared: &std::rc::Rc<std::cell::RefCell<(DocumentController, EditBoxState)>>,
) {
    use egui_kittest::kittest::Queryable as _;
    let sub_rect = h.get_by_label("Subtitle Text").rect();
    let click_pos = egui::pos2(sub_rect.min.x + 18.0, sub_rect.min.y + 12.0);
    h.input_mut().events.extend([
        egui::Event::PointerMoved(click_pos),
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run();
    let world_btn = h
        .query_by_label("world")
        .expect("spellcheck suggestion button 'world' must appear in context menu");
    world_btn.click();
    h.run();
    assert_eq!(
        shared.borrow().0.effective_event_text(0),
        Some("world valid!")
    );

    // Context-menu Undo reverts ONLY the spellcheck replacement (proving both Undo menu & break_coalescing!).
    h.get_by_label("Subtitle Text").click_secondary();
    h.run();
    h.get_by_label("Undo").click();
    h.run();
    assert_eq!(
        shared.borrow().0.effective_event_text(0),
        Some("wrld valid!"),
        "E8: context menu Undo after spell replacement must revert ONLY the replacement"
    );

    // Context-menu Redo restores `"world valid!"`.
    h.get_by_label("Subtitle Text").click_secondary();
    h.run();
    h.get_by_label("Redo").click();
    h.run();
    assert_eq!(
        shared.borrow().0.effective_event_text(0),
        Some("world valid!")
    );
}

#[test]
fn w24_n2_tab_from_comment_checkbox_stays_inside_editbox() {
    use egui_kittest::kittest::Queryable as _;
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Tab test",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 300.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            // Pre-EditBox focusable widget (simulates Titlebar / Menu bar).
            let _ = ui.button("MenuBarSentinel");
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
            let _ = ui.button("GridAfterSentinel");
        });
    h.run();

    // Clicking or focusing Comment and pressing Tab must advance cleanly across EditBox controls:
    // Comment -> Style/Edit/Actor -> Effect -> ... -> Subtitle Text (never escaping to MenuBarSentinel early).
    h.get_by_label("Comment").click();
    h.run();

    let mut reached_actor = false;
    let mut reached_effect = false;
    let mut reached_subtitle = false;
    for step in 0..48 {
        h.key_press(egui::Key::Tab);
        h.run();
        if !reached_subtitle {
            assert!(
                !h.get_by_label("MenuBarSentinel").is_focused(),
                "N2 (step {step}): Tab from Comment jumped out to MenuBarSentinel before reaching Subtitle Text!"
            );
            assert!(
                !h.get_by_label("GridAfterSentinel").is_focused(),
                "N2 (step {step}): Tab exited EditBox before reaching Subtitle Text!"
            );
        }
        if h.get_by_label("Actor").is_focused() {
            reached_actor = true;
        }
        if h.get_by_label("Effect").is_focused() {
            reached_effect = true;
        }
        if h.get_by_label("Subtitle Text").is_focused() {
            reached_subtitle = true;
            break;
        }
    }
    assert!(
        reached_actor,
        "N2: Tab traversal from Comment must visit Actor"
    );
    assert!(
        reached_effect,
        "N2: Tab traversal from Comment must visit Effect"
    );
    assert!(
        reached_subtitle,
        "N2: Tab traversal from Comment must reach Subtitle Text"
    );
}

#[test]
fn w24_n6_color_dialog_enter_applies_hex_without_closing_and_palette_fits() {
    for spec in [ThemeSpec::Light, ThemeSpec::Dark] {
        w24_n6_assert_color_dialog_for_theme(spec);
    }
}

fn w24_n6_assert_color_dialog_for_theme(spec: ThemeSpec) {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "Color dialog test",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let mut st = EditBoxState::default();
    st.open_color_dialog_for_doc(&mut doc, 1);
    let shared = Rc::new(RefCell::new((doc, st)));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(spec);
    let cat = Catalog::for_locale(Locale::En);
    let mut h = Harness::builder()
        .with_size(Vec2::new(980.0, 560.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // 1. All 32 palette swatch buttons must fit strictly inside the dialog rect (no 16th-col clip).
    let dlg_rect = shared
        .borrow()
        .1
        .color_dialog
        .last_dlg_rect
        .expect("dlg rect");
    let pal_buttons: Vec<_> = h.query_all_by_label("Palette swatch").collect();
    assert_eq!(
        pal_buttons.len(),
        32,
        "expected 32 palette swatch buttons in {spec:?}"
    );
    let max_pal_x = pal_buttons
        .iter()
        .map(|b| b.rect().max.x)
        .fold(0.0f32, f32::max);
    assert!(
        max_pal_x <= dlg_rect.max.x - 4.0,
        "N6 ({spec:?}): 16th palette column clips dialog right edge: pal_max_x={max_pal_x} vs dlg_max_x={}",
        dlg_rect.max.x
    );

    // 2. Focusing HTML input, typing #FF00AA and pressing Enter updates color in-place WITHOUT closing.
    let html_node = h
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| n.accesskit_node().value().as_deref() == Some("#FFFFFF"))
        .expect("HTML input");
    html_node.focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.key_press(egui::Key::Backspace);
    h.run();
    let html_focused = h
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(egui_kittest::Node::is_focused)
        .expect("focused HTML input");
    html_focused.type_text("#FF00AA");
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert!(
        shared.borrow().1.has_open_helper_dialog(),
        "N6 ({spec:?}): pressing Enter inside HTML input must apply color without closing dialog"
    );
    assert_eq!(shared.borrow().1.color_dialog.rgb_u8, [0xFF, 0x00, 0xAA]);

    // 3. Focusing ASS input, typing &H00FF88& and pressing Enter updates color in-place WITHOUT closing.
    let ass_node = h
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(|n| {
            n.accesskit_node()
                .value()
                .is_some_and(|v| v.contains("FF00AA") || v.contains("AA00FF"))
        })
        .expect("ASS input");
    ass_node.focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    h.key_press(egui::Key::Backspace);
    h.run();
    let ass_focused = h
        .query_all_by_role(egui::accesskit::Role::TextInput)
        .find(egui_kittest::Node::is_focused)
        .expect("focused ASS input");
    ass_focused.type_text("&H00FF88&");
    h.run();
    h.key_press(egui::Key::Enter);
    h.run();
    assert!(
        shared.borrow().1.has_open_helper_dialog(),
        "N6 ({spec:?}): pressing Enter inside ASS input must apply color without closing dialog"
    );
    assert_eq!(shared.borrow().1.color_dialog.rgb_u8, [0x88, 0xFF, 0x00]);
}

#[test]
fn w24_r1_8_context_menu_cut_and_copy_stay_enabled_on_right_click_over_selection() {
    for locale in [Locale::En, Locale::Vi] {
        w24_r1_8_assert_for_locale(locale);
    }
}

fn w24_r1_8_assert_for_locale(locale: Locale) {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    use std::cell::RefCell;
    use std::rc::Rc;

    let mut script = ScriptFile::new_default();
    script
        .ensure_events_section_mut()
        .push_event(AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(200),
            "First gap line",
        ));
    let mut doc = DocumentController::new(script);
    doc.set_selection(Some(0), &[0]);
    let _ = doc.amend_text(0, "typing", "First gap line!");
    let shared = Rc::new(RefCell::new((doc, EditBoxState::default())));
    let shared_ui = Rc::clone(&shared);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(locale);
    let sub_lbl = cat
        .get("editbox-subtitle-text")
        .unwrap_or("Subtitle Text")
        .to_owned();
    let cut_lbl = cat.get("editbox-ctx-cut").unwrap_or("Cut").to_owned();
    let copy_lbl = cat.get("editbox-ctx-copy").unwrap_or("Copy").to_owned();
    let undo_lbl = cat.get("menu-edit-undo").unwrap_or("Undo").to_owned();
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut fonts_set = false;
    let mut h = Harness::builder()
        .with_size(Vec2::new(780.0, 260.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !fonts_set {
                ui.ctx().set_fonts(fonts.clone());
                fonts_set = true;
            }
            let mut g = shared_ui.borrow_mut();
            let (ref mut doc, ref mut st) = *g;
            let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
        });
    h.run();

    // 1. Ctrl+A inside Subtitle Text, then perform a real 2-frame secondary click inside it.
    h.get_by_label(sub_lbl.as_str()).focus();
    h.run();
    h.key_press_modifiers(egui::Modifiers::COMMAND, egui::Key::A);
    h.run();
    let sub_rect = h.get_by_label(sub_lbl.as_str()).rect();
    let click_pos = egui::pos2(sub_rect.min.x + 28.0, sub_rect.min.y + 12.0);
    h.input_mut().events.extend([
        egui::Event::PointerMoved(click_pos),
        egui::Event::PointerButton {
            pos: click_pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]);
    h.run();
    h.input_mut().events.push(egui::Event::PointerButton {
        pos: click_pos,
        button: egui::PointerButton::Secondary,
        pressed: false,
        modifiers: egui::Modifiers::NONE,
    });
    h.run();

    let cut_btn = h.get_by_label(cut_lbl.as_str());
    let copy_btn = h.get_by_label(copy_lbl.as_str());
    assert!(
        !cut_btn.accesskit_node().is_disabled(),
        "#8 ({locale:?}): Cut must remain enabled when right-clicking over selected text"
    );
    assert!(
        !copy_btn.accesskit_node().is_disabled(),
        "#8 ({locale:?}): Copy must remain enabled when right-clicking over selected text"
    );

    // Clicking Cut removes the selected text and calls break_coalescing so Undo reverts ONLY Cut.
    cut_btn.click();
    h.run();
    assert_eq!(shared.borrow().0.effective_event_text(0), Some(""));
    h.get_by_label(sub_lbl.as_str()).click_secondary();
    h.run();
    h.get_by_label(undo_lbl.as_str()).click();
    h.run();
    assert_eq!(
        shared.borrow().0.effective_event_text(0),
        Some("First gap line!"),
        "#8 ({locale:?}): Undo after context Cut must revert ONLY the Cut, preserving prior typing"
    );

    // 2. Partial word selection (`gap `) + right-click preserves partial selection for Cut/Copy.
    w24_r1_8_assert_partial_sel_cut(&mut h, &shared, &sub_lbl, &cut_lbl, &copy_lbl);
}

fn w24_r1_8_assert_partial_sel_cut(
    h: &mut Harness<'_>,
    shared: &std::rc::Rc<std::cell::RefCell<(DocumentController, EditBoxState)>>,
    sub_lbl: &str,
    cut_lbl: &str,
    copy_lbl: &str,
) {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    h.get_by_label(sub_lbl).focus();
    h.run();
    h.key_press(egui::Key::Home);
    h.run();
    for _ in 0..6 {
        h.key_press(egui::Key::ArrowRight);
        h.run();
    }
    for _ in 0..4 {
        h.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::ArrowRight);
        h.run();
    }
    h.get_by_label(sub_lbl).click_secondary();
    h.run();
    assert!(!h.get_by_label(copy_lbl).accesskit_node().is_disabled());
    h.get_by_label(cut_lbl).click();
    h.run();
    assert_eq!(
        shared.borrow().0.effective_event_text(0),
        Some("First line!")
    );
}

#[test]
fn w24_r1_4_contrast_ink_for_fill_meets_wcag_aa_including_magenta() {
    fn channel_lin(c: u8) -> f64 {
        let u = f64::from(c) / 255.0;
        if u <= 0.04045 {
            u / 12.92
        } else {
            ((u + 0.055) / 1.055).powf(2.4)
        }
    }
    fn rel_lum(col: Color32) -> f64 {
        0.2126 * channel_lin(col.r())
            + 0.7152 * channel_lin(col.g())
            + 0.0722 * channel_lin(col.b())
    }
    fn wcag_ratio(a: Color32, b: Color32) -> f64 {
        let la = rel_lum(a);
        let lb = rel_lum(b);
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    let mag = Color32::from_rgb(255, 0, 255);
    assert_eq!(
        contrast_ink_for_fill(mag),
        Color32::from_rgb(24, 28, 34),
        "#4: Magenta (255,0,255) must select dark ink (5.45:1) instead of light ink (2.70:1)"
    );

    let colors = [
        ("Green", Color32::from_rgb(0, 255, 0)),
        ("Blue", Color32::from_rgb(0, 0, 255)),
        ("Yellow", Color32::from_rgb(255, 255, 0)),
        ("Magenta", mag),
        ("Cyan", Color32::from_rgb(0, 255, 255)),
        ("Red", Color32::from_rgb(255, 0, 0)),
        ("White", Color32::from_rgb(255, 255, 255)),
        ("Black", Color32::from_rgb(0, 0, 0)),
    ];
    for (name, fill) in colors {
        let ink = contrast_ink_for_fill(fill);
        let ratio = wcag_ratio(ink, fill);
        assert!(
            ratio >= 4.5,
            "#4: contrast ink {ink:?} on {name} {fill:?} yielded WCAG contrast {ratio:.2}:1 (< 4.5:1)"
        );
    }
}

#[test]
fn w24_r1_e1_disabled_row3_vi_no_panic_and_renders_all_four_ab_buttons() {
    use egui_kittest::kittest::{NodeT as _, Queryable as _};
    use std::cell::RefCell;
    use std::rc::Rc;

    for locale in [Locale::En, Locale::Vi] {
        let script = ScriptFile::new_default();
        let doc = DocumentController::new(script);
        let st = EditBoxState::default();
        let shared = Rc::new(RefCell::new((doc, st)));
        let shared_ui = Rc::clone(&shared);
        let pal = theme::palette(ThemeSpec::Dark);
        let cat = Catalog::for_locale(locale);
        let tip1 = cat
            .get("editbox-color-1c")
            .unwrap_or("Primary colour (\\1c)")
            .to_owned();
        let tip2 = cat
            .get("editbox-color-2c")
            .unwrap_or("Secondary colour (\\2c)")
            .to_owned();
        let tip3 = cat
            .get("editbox-color-3c")
            .unwrap_or("Outline colour (\\3c)")
            .to_owned();
        let tip4 = cat
            .get("editbox-color-4c")
            .unwrap_or("Shadow colour (\\4c)")
            .to_owned();
        let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
        let mut fonts_set = false;
        let mut h = Harness::builder()
            .with_size(Vec2::new(780.0, 260.0))
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !fonts_set {
                    ui.ctx().set_fonts(fonts.clone());
                    fonts_set = true;
                }
                let mut g = shared_ui.borrow_mut();
                let (ref mut doc, ref mut st) = *g;
                let _ = show_edit_box(ui, doc, st, None, &pal, &cat);
            });
        h.run();

        for tip in [&tip1, &tip2, &tip3, &tip4] {
            let btn = h.query_by_label(tip.as_str()).unwrap_or_else(|| {
                panic!("disabled Row 3 ({locale:?}) must render AB button {tip:?}")
            });
            assert!(btn.accesskit_node().is_disabled());
        }
        let glyphs: Vec<&str> = ["B", "I", "U", "S", "fn"]
            .into_iter()
            .filter(|g| {
                h.output()
                    .shapes
                    .iter()
                    .any(|cs| matches!(&cs.shape, egui::Shape::Text(t) if t.galley.text() == *g))
            })
            .collect();
        assert_eq!(
            glyphs,
            vec!["B", "I", "U", "S", "fn"],
            "disabled Row 3 ({locale:?}) must render fixed B/I/U/S/fn glyphs rather than sliced locale labels"
        );
    }
}
