use super::*;
use egui_kittest::Harness;
use i18n_catalog::Locale;
use theme::ThemeSpec;

fn sample_script(n: usize) -> ScriptFile {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..n {
        #[allow(clippy::cast_possible_truncation)]
        let s = u32::try_from(i).unwrap_or(0) * 100;
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(s),
                AssTime::from_cs(s + 120),
                r"{\an5}Hello\Nsubtitle world",
            ),
        );
    }
    script
}

#[allow(clippy::too_many_arguments)]
fn run_grid_frame(
    ctx: &egui::Context,
    screen: Rect,
    events: Vec<egui::Event>,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    video_cs: Option<u32>,
    pal: &Palette,
    cat: &Catalog,
) -> (egui::FullOutput, Option<GridAction>) {
    let mut emitted = None;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            events,
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                emitted = show_subtitle_grid(ui, script, state, video_cs, pal, cat);
            });
        },
    );
    out.textures_delta.clear();
    (out, emitted)
}

#[test]
fn virtualised_grid_renders_with_kittest_and_default_hidden_columns() {
    let script = sample_script(1_000);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(state.model.columns.layer);
    assert!(state.model.columns.actor);
    assert!(state.model.columns.effect);
    assert!(state.model.columns.margin_l);
    assert!(state.model.columns.cps);
    assert!(!state.is_column_shown(GridColumn::Actor));
    assert!(!state.is_column_shown(GridColumn::Layer));
    assert!(!state.is_column_shown(GridColumn::Effect));
    assert!(!state.is_column_shown(GridColumn::MarginL));

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let mut inited = false;
    let mut harness = Harness::new_ui(move |ui| {
        if !inited {
            ui.ctx().set_fonts(fonts.clone());
            inited = true;
        }
        let _ = show_subtitle_grid(ui, &script, &mut state, Some(150), &pal, &cat);
    });
    harness.run();
}

/// Regression: cross-frame `Arc<Galley>` caches kept stale atlas UVs / pixels-per-point
/// after egui rebuilt its font atlas (garbled header and cells in the first real build).
#[test]
fn grid_galleys_are_fresh_after_atlas_rebuild() {
    let mut script = sample_script(40);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let frame = |ctx: &egui::Context, script: &ScriptFile, state: &mut SubtitleGridState| {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = show_subtitle_grid(ui, script, state, None, &pal, &cat);
        });
        out.textures_delta.clear();
        let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
        assert!(
            galleys.iter().any(|g| g.job.text == "Start"),
            "header must be painted"
        );
        ui_theme::galley_check::count_stale(ctx, &out.shapes)
    };
    assert_eq!(frame(&ctx, &script, &mut state), 0);
    assert_eq!(frame(&ctx, &script, &mut state), 0);

    // New glyphs (Vietnamese + CJK) land in the atlas, then the scale changes.
    let sec = script.ensure_events_section_mut();
    for i in 0..40usize {
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(1_000),
                AssTime::from_cs(2_000),
                "Tiếng Việt ắặẳẵ ứừửữự ờởỡợ 日本語の字幕テスト 漢字かな",
            ),
        );
    }
    state.sync_from_script(&script);
    assert_eq!(frame(&ctx, &script, &mut state), 0);
    ctx.set_pixels_per_point(1.5);
    assert_eq!(frame(&ctx, &script, &mut state), 0);
    assert_eq!(frame(&ctx, &script, &mut state), 0);
    ctx.set_pixels_per_point(1.0);
    assert_eq!(frame(&ctx, &script, &mut state), 0);

    // Rebuilding the fonts invalidates every galley.
    let gen_before = state.galley_epoch.sync(&ctx);
    ctx.set_fonts(egui::FontDefinitions::default());
    assert_eq!(frame(&ctx, &script, &mut state), 0);
    assert!(
        state.galley_epoch.sync(&ctx) > gen_before,
        "font rebuild not noticed"
    );

    // Fill the glyph atlas past egui's reset threshold with many large glyph sizes.
    let mut filled = false;
    for round in 0..400u32 {
        #[allow(clippy::cast_precision_loss)]
        let size = 40.0 + round as f32 * 0.37;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = ui.fonts_mut(|f| {
                f.layout_no_wrap(
                    "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz".to_owned(),
                    FontId::proportional(size),
                    Color32::WHITE,
                )
            });
            // The method path form does not satisfy the higher-ranked closure bound.
            #[allow(clippy::redundant_closure_for_method_calls)]
            let ratio = ui.fonts(|f| f.font_atlas_fill_ratio());
            filled = ratio > 0.8;
        });
        out.textures_delta.clear();
        if filled {
            break;
        }
    }
    assert!(filled, "could not fill the font atlas for the reset test");
    let gen_before = state.galley_epoch.sync(&ctx);
    assert_eq!(
        frame(&ctx, &script, &mut state),
        0,
        "stale galleys after atlas reset"
    );
    assert!(
        state.galley_epoch.sync(&ctx) > gen_before,
        "atlas reset not noticed by the galley epoch"
    );
}

#[test]
fn karaoke_only_detection_and_consecutive_marker_collapsing() {
    assert!(is_karaoke_only_block(r"\k40"));
    assert!(is_karaoke_only_block(r"\kf50\ko20\K10"));
    assert!(!is_karaoke_only_block(r"\k40\blur2"));
    assert!(!is_karaoke_only_block(r"\an8\pos(960,80)"));
    assert!(!is_karaoke_only_block("comment"));
    assert!(!is_karaoke_only_block(r"\kt40"));

    let cfg = GridDisplayConfig::default();
    let mut out = String::new();
    let mut markers = Vec::new();

    // Karaoke-only line with hide_karaoke_only=true -> plain syllables, zero markers.
    format_grid_row_text(
        r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
        &cfg,
        HiddenTagMarker::SmallDot,
        true,
        &mut out,
        &mut markers,
    );
    assert_eq!(markers, [] as [u16; 0]);
    assert_eq!(out, "Nigetaku naru");

    // Karaoke-only line with hide_karaoke_only=false -> markers emitted at exact offsets.
    format_grid_row_text(
        r"{\k40}Ni{\k50}ge",
        &cfg,
        HiddenTagMarker::SmallDot,
        false,
        &mut out,
        &mut markers,
    );
    assert_eq!(markers, vec![0, 2]);
    assert_eq!(out, "Nige");

    // Consecutive hidden blocks emit ONE marker per override block (never merged).
    format_grid_row_text(
        r"{\an8}{\blur2}Typeset",
        &cfg,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut markers,
    );
    assert_eq!(markers, vec![0, 0]);
    assert_eq!(out, "Typeset");

    // Default SubtitleGridState uses AegisubCircle with hide_karaoke_only_markers = false.
    let def = SubtitleGridState::default();
    assert_eq!(def.tag_marker, HiddenTagMarker::AegisubCircle);
    assert!(!def.hide_karaoke_only_markers);
    format_grid_row_text(
        r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
        &cfg,
        def.tag_marker,
        def.hide_karaoke_only_markers,
        &mut out,
        &mut markers,
    );
    assert_eq!(markers, vec![0, 2, 4, 6, 9, 11]);
    assert_eq!(out, "Nigetaku naru");

    // Plain line has zero markers.
    format_grid_row_text(
        "Plain Vietnamese: Ầ, ữ, ỗ",
        &cfg,
        HiddenTagMarker::SmallDot,
        true,
        &mut out,
        &mut markers,
    );
    assert_eq!(markers, [] as [u16; 0]);
    assert_eq!(out, "Plain Vietnamese: Ầ, ữ, ỗ");
}

#[test]
fn grid_tag_markers_render_karaoke_typeset_plain_in_all_themes_at_200_dpi() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::ZERO,
            AssTime::from_cs(240),
            r"{\k40}Ni{\k50}ge{\k60}ta{\k30}ku {\k40}na{\k50}ru",
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(240),
            AssTime::from_cs(420),
            r"{\an8\pos(960,80)\blur2}Typeset sign / Tiêu đề cảnh",
        ),
    );
    sec.insert_event(
        2,
        AssEvent::dialogue(
            AssTime::from_cs(420),
            AssTime::from_cs(600),
            r"Plain line with stacked diacritics: Ầ, ữ, ỗ",
        ),
    );

    let themes = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 65,
        },
    ];
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    for spec in themes {
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        let pal = theme::palette(spec);
        let cat = Catalog::for_locale(Locale::En);
        let script_c = script.clone();
        let fonts_c = fonts.clone();
        let mut inited = false;
        let mut harness = Harness::builder()
            .with_size(Vec2::new(720.0, 220.0))
            .with_pixels_per_point(2.0)
            .with_accessibility_check(false)
            .build_ui(move |ui| {
                if !inited {
                    ui.ctx().set_fonts(fonts_c.clone());
                    inited = true;
                }
                let _ = show_subtitle_grid(ui, &script_c, &mut state, None, &pal, &cat);
            });
        harness.run();
    }
}

#[test]
fn quick_filter_matches_fields_and_overlaps_and_clears() {
    let src = concat!(
        "[Script Info]\n",
        "ScriptType: v4.00+\n\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:04.00,Default,Alice,0,0,0,fx1,Hello world\n",
        "Dialogue: 0,0:00:02.00,0:00:05.00,Sign,Bob,0,0,0,,Overlapping sign\n",
        "Dialogue: 0,0:00:10.00,0:00:12.00,Default,Charlie,0,0,0,kara,Solo line\n",
    );
    let script = ass_core::parse_ass(src).value;
    let mut grid = SubtitleGridState::default();
    grid.sync_from_script(&script);
    assert_eq!(grid.model.visible_row_count(), 3);

    // Filter by Style
    grid.filter.style = "sign".to_string();
    grid.apply_quick_filter(&script);
    assert_eq!(grid.model.visible_row_count(), 1);
    assert_eq!(grid.model.logical_row_at_visible(0), Some(1));

    // Filter by Overlaps only
    grid.filter.clear();
    grid.filter.overlaps_only = true;
    grid.apply_quick_filter(&script);
    assert_eq!(grid.model.visible_row_count(), 2);
    assert_eq!(grid.model.logical_row_at_visible(0), Some(0));
    assert_eq!(grid.model.logical_row_at_visible(1), Some(1));

    // Filter by Actor + Effect + Text
    grid.filter.clear();
    grid.filter.actor = "char".to_string();
    grid.filter.effect = "KARA".to_string();
    grid.filter.text = "solo".to_string();
    grid.apply_quick_filter(&script);
    assert_eq!(grid.model.visible_row_count(), 1);
    assert_eq!(grid.model.logical_row_at_visible(0), Some(2));

    // Clear restores all rows
    grid.filter.clear();
    grid.apply_quick_filter(&script);
    assert_eq!(grid.model.visible_row_count(), 3);
}

#[test]
fn grid_filter_whitespace_only_is_inactive() {
    let mut f = GridFilter::default();
    assert!(!f.is_active());
    f.style = "   ".to_owned();
    f.actor = "\t".to_owned();
    f.effect = " \n ".to_owned();
    f.text = "   ".to_owned();
    assert!(!f.is_active());
    f.text = " a ".to_owned();
    assert!(f.is_active());
}

#[test]
fn row_display_text_filters_unhydrated_rows() {
    let script = sample_script(100);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(state.row_display_text(0).is_some());
    assert!(state.row_display_text(63).is_some());
    assert!(state.row_display_text(64).is_none());
    assert!(state.row_display_text(99).is_none());
}

#[test]
fn tag_marker_truncation_does_not_push_after_max_chars() {
    let cfg = GridDisplayConfig {
        mode: TagDisplayMode::Simplify,
        max_chars: Some(5),
        ellipsis: "...",
        ..GridDisplayConfig::default()
    };
    let mut out = String::new();
    let mut markers = Vec::new();
    format_grid_row_text(
        r"{\i1}Hello{\b1}world",
        &cfg,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut markers,
    );
    assert_eq!(out, "Hello...");
    assert_eq!(markers, vec![0]);

    let mut inline_markers = InlineMarkers::default();
    let _ = hydrate_row_text(
        r"{\i1}Hello{\b1}world",
        false,
        "",
        0,
        100,
        &cfg,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut inline_markers,
    );
    assert_eq!(out, "Hello...");
    assert_eq!(inline_markers.as_slice(), &[0]);
}

#[test]
fn compute_text_cps_counts_literal_backslashes() {
    // Duration = 100 cs (1.0 s), so CPS == visible_chars.
    assert_eq!(compute_text_cps(r"a\Nb", 0, 100), 2);
    assert_eq!(compute_text_cps(r"a\nb", 0, 100), 2);
    assert_eq!(compute_text_cps(r"a\hb", 0, 100), 2);
    assert_eq!(compute_text_cps(r"a\xb", 0, 100), 4);
    assert_eq!(compute_text_cps(r"a\\b", 0, 100), 4);
    assert_eq!(compute_text_cps(r"a\", 0, 100), 2);
    assert_eq!(compute_text_cps(r"a\{\i1}b", 0, 100), 3);

    // Verify fused hydrate_row_text agrees with compute_text_cps.
    let cfg = GridDisplayConfig::default();
    let mut out = String::new();
    let mut markers = InlineMarkers::default();
    for raw in [r"a\Nb", r"a\xb", r"a\\b", r"a\", r"a\{\i1}b"] {
        let expected = compute_text_cps(raw, 0, 100);
        let (got, _) = hydrate_row_text(
            raw,
            false,
            "",
            0,
            100,
            &cfg,
            HiddenTagMarker::AegisubCircle,
            false,
            &mut out,
            &mut markers,
        );
        assert_eq!(got, expected, "mismatch for {raw:?}");
    }
}

#[test]
fn spell_last_visible_range_updates_without_one_frame_lag() {
    let script = sample_script(500);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(250);
    state.scroll_to_active();

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    assert!(
        state.spell.last_visible_range.contains(&250),
        "expected row 250 in immediate visible range {:?}",
        state.spell.last_visible_range
    );
}

#[test]
fn classic_light_overlap_and_vis_frame_bars_painted_after_num_bg() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(400), "First"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(500), "Overlap"),
    );

    let mut state = SubtitleGridState {
        classic_light_colors: true,
        ..Default::default()
    };
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    // t = 250 cs is inside both overlapping rows (0 and 1).
    let (out, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        Some(250),
        &pal,
        &cat,
    );

    let overlap_col = rgba(pal.grid_overlap);
    let focus_col = rgba(pal.focus_ring);
    let num_bg = Color32::from_rgb(196, 236, 201);
    let num_bg_sel = Color32::from_rgb(156, 226, 180);

    let mut first_num_bg_idx = None;
    let mut first_overlap_idx = None;
    let mut first_focus_idx = None;
    for (i, cs) in out.shapes.iter().enumerate() {
        if let egui::Shape::Rect(r) = &cs.shape {
            if r.fill == num_bg || r.fill == num_bg_sel {
                first_num_bg_idx.get_or_insert(i);
            } else if r.fill == overlap_col && (r.rect.width() - 2.5).abs() < 0.1 {
                first_overlap_idx.get_or_insert(i);
            } else if r.fill == focus_col && (r.rect.width() - 2.5).abs() < 0.1 {
                first_focus_idx.get_or_insert(i);
            }
        }
    }
    let num_idx = first_num_bg_idx.expect("Classic Light LineNumber bg must be painted");
    let ov_idx = first_overlap_idx.expect("overlap indicator bar must be painted");
    let vf_idx = first_focus_idx.expect("video-frame indicator bar must be painted");
    assert!(
        ov_idx > num_idx && vf_idx > num_idx,
        "indicator bars ({ov_idx}, {vf_idx}) must be painted after LineNumber bg ({num_idx})"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn context_menu_jump_next_speech_and_continuous_guard() {
    let script = sample_script(5);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(0); // sel_count == 1

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 500.0));
    let click_events = |pos: Pos2, button: egui::PointerButton| {
        vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos,
                button,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ]
    };

    // Frame 1: initial layout; Frame 2: right-click row 0; Frame 3: render open menu.
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let _ = run_grid_frame(
        &ctx,
        screen,
        click_events(Pos2::new(100.0, 35.0), egui::PointerButton::Secondary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut snap_y = None;
    let mut jump_rect = None;
    let mut cont_rect = None;
    let expected_jump = cat
        .get("grid-ctx-jump-next-speech")
        .unwrap_or("Jump to next speech");
    for cs in &out.shapes {
        if let egui::Shape::Text(t) = &cs.shape {
            if t.galley.job.text == "Snap to Scene" {
                snap_y = Some(t.pos.y);
            } else if t.galley.job.text == expected_jump {
                jump_rect = Some(Rect::from_min_size(t.pos, t.galley.size()));
            } else if t.galley.job.text == "Make Times Continuous (Change Start)" {
                cont_rect = Some(Rect::from_min_size(t.pos, t.galley.size()));
            }
        }
    }
    let snap_y = snap_y.expect("Snap to Scene item should be visible in context menu");
    let jump_rect = jump_rect.expect("Jump to next speech item should be visible in context menu");
    let cont_rect = cont_rect.expect("Make Times Continuous item should be visible");
    assert!(
        jump_rect.top() > snap_y,
        "Jump to next speech must appear right after Snap to Scene"
    );

    // Click "Jump to next speech" -> emits Command("timing/jump_to_next_speech") and closes menu.
    let (_, emitted) = run_grid_frame(
        &ctx,
        screen,
        click_events(jump_rect.center(), egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(
        emitted,
        Some(GridAction::Command("timing/jump_to_next_speech"))
    );

    // Re-open menu with sel_count == 1 and verify disabled "Make Times Continuous" emits None.
    let _ = run_grid_frame(
        &ctx,
        screen,
        click_events(Pos2::new(100.0, 35.0), egui::PointerButton::Secondary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (_, cont_emitted) = run_grid_frame(
        &ctx,
        screen,
        click_events(cont_rect.center(), egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(cont_emitted, None);
}

#[test]
#[allow(clippy::too_many_lines)]
fn second_column_default_off_and_renders_matched_and_unmatched_with_palette_colors() {
    let mut main_script = ScriptFile::new_default();
    let msec = main_script.ensure_events_section_mut();
    msec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Main line 1"),
    );
    msec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(800), AssTime::from_cs(900), "Main line 2"),
    );

    let mut sec_script = ScriptFile::new_default();
    let ssec = sec_script.ensure_events_section_mut();
    ssec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(120),
            AssTime::from_cs(280),
            "Second translation 1",
        ),
    );
    let second_sub = second_sub::SecondSubController::from_script(
        sec_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&main_script);
    // Default OFF.
    assert!(!state.model.columns.second);
    assert!(!state.is_column_shown(GridColumn::Second));

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 220.0));

    // When column is off, second text must not appear.
    let mut out_off = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_subtitle_grid_with_second_sub(
                    ui,
                    &main_script,
                    &mut state,
                    None,
                    Some(&second_sub),
                    &pal,
                    &cat,
                );
            });
        },
    );
    out_off.textures_delta.clear();
    assert!(
        !ui_theme::galley_check::text_galleys(&out_off.shapes)
            .iter()
            .any(|g| g.job.text == "Second translation 1"),
        "Second column must not render when disabled"
    );

    // Enable Second column: matched row uses text_secondary, unmatched row renders "—" in text_disabled.
    state.model.columns.second = true;
    assert!(state.is_column_shown(GridColumn::Second));
    let mut out_on = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let _ = show_subtitle_grid_with_second_sub(
                    ui,
                    &main_script,
                    &mut state,
                    None,
                    Some(&second_sub),
                    &pal,
                    &cat,
                );
            });
        },
    );
    out_on.textures_delta.clear();
    let mut saw_matched = false;
    let mut saw_unmatched = false;
    for cs in &out_on.shapes {
        if let egui::Shape::Text(t) = &cs.shape {
            if t.galley.job.text == "Second translation 1"
                && t.fallback_color == rgba(pal.text_secondary)
            {
                saw_matched = true;
            } else if t.galley.job.text == "—" && t.fallback_color == rgba(pal.text_disabled) {
                saw_unmatched = true;
            }
        }
    }
    assert!(
        saw_matched,
        "expected matched second-sub text in palette.text_secondary"
    );
    assert!(
        saw_unmatched,
        "expected unmatched '—' in palette.text_disabled"
    );
}

#[test]
fn filtered_rows_at_256_stride_do_not_collide_in_row_cache() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..600usize {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 10),
            AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 10 + 50),
            if i == 0 {
                "Row Zero"
            } else if i == 256 {
                "Row TwoFiftySix"
            } else if i == 512 {
                "Row FiveTwelve"
            } else {
                "Skip"
            },
        );
        if i == 0 || i == 256 || i == 512 {
            ev.set_style("Keep".to_owned());
        }
        sec.insert_event(i, ev);
    }

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.filter.style = "Keep".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(state.model.visible_row_count(), 3);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
    let texts: Vec<&str> = galleys.iter().map(|g| g.job.text.as_str()).collect();
    assert!(
        texts.contains(&"Row Zero"),
        "missing Row Zero in painted galleys: {texts:?}"
    );
    assert!(
        texts.contains(&"Row TwoFiftySix"),
        "missing Row TwoFiftySix in painted galleys: {texts:?}"
    );
    assert!(
        texts.contains(&"Row FiveTwelve"),
        "missing Row FiveTwelve in painted galleys: {texts:?}"
    );
}

#[test]
fn negative_layer_renders_minus_sign_on_cold_path() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let mut ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "Neg layer");
    ev.set_layer(-5);
    sec.insert_event(0, ev);

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(state.is_column_shown(GridColumn::Layer));

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    // Frame 1 is the cold path where Layer paints via `digit_galleys`.
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
    let texts: Vec<&str> = galleys.iter().map(|g| g.job.text.as_str()).collect();
    assert!(
        texts.contains(&"-") && texts.contains(&"5"),
        "expected '-' and '5' digit galleys for negative Layer on cold path: {texts:?}"
    );
}

#[test]
fn format_ass_time_handles_over_999_hours_without_truncation() {
    let mut buf = String::new();
    // 1000 hours = 360_000_000 cs.
    format_ass_time_into(AssTime::from_cs(360_000_000), &mut buf);
    assert_eq!(buf, "1000:00:00.00");

    // u32::MAX cs = 11930:27:52.95 (must never wrap or panic).
    format_ass_time_into(AssTime::from_cs(u32::MAX), &mut buf);
    assert_eq!(buf, "11930:27:52.95");
}

#[test]
fn key_end_jumps_to_bottom_in_single_frame_on_large_script() {
    let script = sample_script(5_000);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(0);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 320.0));

    // Frame 1: top of grid.
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    assert!(state.spell.last_visible_range.contains(&0));

    // Frame 2: press End -> settles at bottom row 4999 in one frame.
    let end_key = vec![egui::Event::Key {
        key: Key::End,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (_, act) = run_grid_frame(&ctx, screen, end_key, &script, &mut state, None, &pal, &cat);
    assert_eq!(
        act,
        Some(GridAction::SelectionChanged { active: Some(4999) })
    );
    assert!(
        state.spell.last_visible_range.contains(&4999),
        "End key must bring last row into view immediately, got {:?}",
        state.spell.last_visible_range
    );
}

#[test]
fn accesskit_tree_exposes_grid_table_and_visible_rows() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..200u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 150),
            format!("Subtitle line #{i}"),
        );
        if i == 2 {
            ev.set_style("SignStyle".to_owned());
        }
        sec.insert_event(i as usize, ev);
    }

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(2);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 320.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let update = out
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update must be emitted when enabled");

    let table_node = update
        .nodes
        .iter()
        .find(|(_, n)| n.role() == egui::accesskit::Role::Table)
        .map(|(_, n)| n)
        .expect("expected Role::Table container for subtitle grid");
    assert_eq!(table_node.label(), Some("Subtitle Grid"));
    assert_eq!(table_node.row_count(), Some(200));
    assert!(table_node.scroll_y().is_some());
    assert!(
        !table_node.children().is_empty(),
        "Table node must expose visible row children"
    );

    let row_nodes: Vec<&egui::accesskit::Node> = update
        .nodes
        .iter()
        .filter(|(_, n)| n.role() == egui::accesskit::Role::Row)
        .map(|(_, n)| n)
        .collect();
    assert!(
        row_nodes.len() >= 5 && row_nodes.len() < 200,
        "expected only visible rows in AccessKit tree, got {}",
        row_nodes.len()
    );

    let selected_row = row_nodes
        .iter()
        .find(|n| n.label().is_some_and(|l| l.contains("Subtitle line #2")))
        .expect("expected visible row #2 node");
    let label = selected_row.label().unwrap_or("");
    assert!(
        label.contains("Line 3"),
        "missing 1-based line number: {label}"
    );
    assert!(label.contains("0:00:02.00"), "missing start time: {label}");
    assert!(label.contains("0:00:03.50"), "missing end time: {label}");
    assert!(label.contains("SignStyle"), "missing style: {label}");
    assert_eq!(
        selected_row.is_selected(),
        Some(true),
        "active/selected row must report selected=true"
    );

    let unselected_row = row_nodes
        .iter()
        .find(|n| n.label().is_some_and(|l| l.contains("Subtitle line #0")))
        .expect("expected visible row #0 node");
    assert_eq!(unselected_row.is_selected(), Some(false));
}

#[test]
fn column_header_edge_drag_resizes_start_column_and_persists_in_settings() {
    let script = sample_script(50);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let start_idx = SubtitleGridState::column_index(GridColumn::Start);
    let initial_start_w = state.column_widths[start_idx];
    let ln_w = state.column_widths[SubtitleGridState::column_index(GridColumn::LineNumber)];

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 400.0));

    // Frame 1: render populated grid to establish header layout.
    let _ = run_grid_frame(
        &ctx,
        screen,
        Vec::new(),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );

    // Default CentralPanel inner margin is 8.0 px on each side.
    // Visible columns on sample_script: LineNumber (40.0), Start (74.0), End (74.0), Cps (34.0), Style (92.0), Text.
    let start_edge_x = 8.0 + ln_w + initial_start_w;
    let header_mid_y = 8.0 + state.row_height * 0.5;

    // Frame 2: pointer down on the right edge of the Start header.
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(Pos2::new(start_edge_x, header_mid_y)),
            egui::Event::PointerButton {
                pos: Pos2::new(start_edge_x, header_mid_y),
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );

    // Frame 3: drag +40 px to the right.
    let drag_dx = 40.0_f32;
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerMoved(Pos2::new(
            start_edge_x + drag_dx,
            header_mid_y,
        ))],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );

    // Frame 4: release pointer button.
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerButton {
            pos: Pos2::new(start_edge_x + drag_dx, header_mid_y),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        }],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );

    let expected_w = initial_start_w + drag_dx;
    assert!(
        (state.column_widths[start_idx] - expected_w).abs() < 1.0,
        "expected Start width ~{expected_w}, got {}",
        state.column_widths[start_idx]
    );

    // Verify resized widths persist cleanly through settings::AppSettings::ui_state.grid_column_widths.
    let mut prefs = settings::AppSettings::default();
    prefs.ui_state.grid_column_widths = Some(state.column_widths);
    let json = prefs.save_json().expect("save settings json");
    let restored = settings::AppSettings::load_json(&json).expect("reload settings json");
    let restored_w = restored
        .ui_state
        .grid_column_widths
        .expect("grid_column_widths must be persisted")[start_idx];
    assert!((restored_w - state.column_widths[start_idx]).abs() < 1e-3);
}

#[test]
fn vi_locale_emits_localized_grid_a11y_label() {
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Xin chào".to_owned(),
        ),
    );
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat_vi = Catalog::for_locale(Locale::Vi);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    ctx.enable_accesskit();

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 320.0));
    let (out, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );
    let update = out
        .platform_output
        .accesskit_update
        .expect("AccessKit tree update must be emitted");
    let table_node = update
        .nodes
        .iter()
        .find(|(_, n)| n.role() == egui::accesskit::Role::Table)
        .map(|(_, n)| n)
        .expect("expected Role::Table node");
    assert_eq!(table_node.label(), Some("Bảng phụ đề"));
}

#[test]
#[allow(clippy::too_many_lines)]
fn top_visible_row_always_snapped_to_whole_row_for_non_multiple_viewport_heights() {
    let script = sample_script(40);
    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));

    // Exact non-multiple grid body height: header = 22.0, body = 193.0 (8 full rows = 176.0, remainder = 17.0).
    let row_h = 22.0_f32;
    let body_h = 193.0_f32;
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, row_h + body_h));

    let run_exact_body = |ctx: &egui::Context,
                          events: Vec<egui::Event>,
                          state: &mut SubtitleGridState|
     -> egui::FullOutput {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                events,
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        let _ = show_subtitle_grid(ui, &script, state, None, &pal, &cat);
                    });
            },
        );
        out.textures_delta.clear();
        out
    };

    let assert_snapped = |state: &SubtitleGridState, label: &str| {
        let rem = state.model.scroll_y % row_h;
        let dist = rem.min(row_h - rem);
        assert!(
            dist < 0.01,
            "{label}: scroll_y={} is not a whole-row multiple of {row_h}",
            state.model.scroll_y
        );
    };

    // 1. Initial row 0.
    let _ = run_exact_body(&ctx, vec![], &mut state);
    assert_eq!(state.model.scroll_y, 0.0);
    assert_snapped(&state, "row 0");

    // 2. Small wheel notch downward (< row_height = -5.0) must advance by 1 full row without sticking.
    let _ = run_exact_body(
        &ctx,
        vec![
            egui::Event::PointerMoved(Pos2::new(200.0, 100.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -5.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut state,
    );
    assert_snapped(&state, "after small wheel notch down");
    assert!(
        (state.model.scroll_y - row_h).abs() < 0.01,
        "expected 1 full row step ({row_h}), got {}",
        state.model.scroll_y
    );

    // Paint settled frame and confirm the top row's painted text starts cleanly below header (`y >= 22.0`).
    let out_row1 = run_exact_body(&ctx, vec![], &mut state);
    assert_eq!(state.spell.last_visible_range.start, 1);
    let top_cell = ui_theme::galley_check::text_galleys(&out_row1.shapes);
    assert!(
        top_cell.iter().any(|g| g.job.text == "2"),
        "expected row #2 to be top visible row"
    );

    // 3. Small wheel notch upward (< row_height = +5.0) returns cleanly to row 0.
    let _ = run_exact_body(
        &ctx,
        vec![
            egui::Event::PointerMoved(Pos2::new(200.0, 100.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, 5.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut state,
    );
    assert_snapped(&state, "after small wheel notch up");
    assert!(state.model.scroll_y.abs() < 0.01);
    let _ = run_exact_body(&ctx, vec![], &mut state);

    // 4. Jump to a middle row (row 20 -> active_y below viewport -> exact multiple of row_h).
    state.model.click(20);
    state.scroll_to_active();
    let _ = run_exact_body(&ctx, vec![], &mut state);
    assert_snapped(&state, "middle row 20");
    assert!(state.spell.last_visible_range.contains(&20));

    // 5. Jump to the very last row (row 39) -> max_top_row = 40 - 8 = 32 -> scroll_y = 32 * 22 = 704.0 (NOT fractional 687.0!).
    state.model.click(39);
    state.scroll_to_active();
    let _ = run_exact_body(&ctx, vec![], &mut state);
    assert_snapped(&state, "last row 39");
    let expected_bottom_y = 32.0 * row_h;
    assert!(
        (state.model.scroll_y - expected_bottom_y).abs() < 0.01,
        "expected bottom scroll_y={expected_bottom_y}, got {}",
        state.model.scroll_y
    );
    assert_eq!(state.spell.last_visible_range.start, 32);
    assert!(state.spell.last_visible_range.contains(&39));

    // 6. Wheel down past bottom stays pinned to exact max_scroll_y (no fractional clamp!).
    let _ = run_exact_body(
        &ctx,
        vec![
            egui::Event::PointerMoved(Pos2::new(200.0, 100.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -50.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &mut state,
    );
    assert_snapped(&state, "wheel down at bottom");
    assert!((state.model.scroll_y - expected_bottom_y).abs() < 0.01);
}
