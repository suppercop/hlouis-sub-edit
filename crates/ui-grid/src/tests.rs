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
    assert!(state.model.columns.margin_r);
    assert!(state.model.columns.margin_v);
    assert!(state.model.columns.cps);
    assert!(!state.is_column_shown(GridColumn::Actor));
    assert!(!state.is_column_shown(GridColumn::Layer));
    assert!(!state.is_column_shown(GridColumn::Effect));
    assert!(!state.is_column_shown(GridColumn::MarginL));
    assert!(!state.is_column_shown(GridColumn::MarginR));
    assert!(!state.is_column_shown(GridColumn::MarginV));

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
fn quick_filter_rechecks_peers_when_one_row_changes_overlap() {
    let mut script = ScriptFile::new_default();
    let events = script.ensure_events_section_mut();
    for (row, (start, end, text)) in [(100, 200, "A"), (150, 250, "B"), (300, 400, "show C")]
        .into_iter()
        .enumerate()
    {
        events.insert_event(
            row,
            AssEvent::dialogue(AssTime::from_cs(start), AssTime::from_cs(end), text),
        );
    }
    let mut grid = SubtitleGridState::default();
    grid.sync_from_script(&script);
    grid.filter.overlaps_only = true;
    grid.apply_quick_filter(&script);
    grid.model.set_selection(Some(0), &[0]);

    let visible = |grid: &SubtitleGridState| {
        (0..grid.model.visible_row_count())
            .map(|i| grid.model.logical_row_at_visible(i).expect("visible row"))
            .collect::<Vec<_>>()
    };
    assert_eq!(visible(&grid), vec![0, 1]);

    // Same two operations the main Edit Box uses after committing one timing field.
    let edit = |grid: &mut SubtitleGridState,
                script: &mut ScriptFile,
                start,
                end,
                text_override: Option<&str>| {
        let a = script
            .ensure_events_section_mut()
            .get_event_mut(0)
            .expect("row A");
        a.set_start(AssTime::from_cs(start));
        a.set_end(AssTime::from_cs(end));
        let text = if let Some(text) = text_override {
            text
        } else {
            a.text()
        };
        grid.sync_row_with_text(0, a, text);
        let _ = grid.update_quick_filter_row(script, 0, text_override);
    };
    // Extending A introduces C while A and B still overlap.
    edit(&mut grid, &mut script, 100, 330, None);
    assert!(grid.model.is_overlapping(2), "timing index recognizes C");
    assert_eq!(
        visible(&grid),
        vec![0, 1, 2],
        "discover newly overlapping peer"
    );
    assert_eq!(grid.model.active_row(), Some(0));

    // Moving A's start to B's end leaves A and C overlapping but excludes B.
    edit(&mut grid, &mut script, 250, 330, None);
    assert!(!grid.model.is_overlapping(1), "touching is not overlap");
    assert_eq!(
        visible(&grid),
        vec![0, 2],
        "drop no-longer-overlapping peer"
    );
    assert_eq!(grid.model.active_row(), Some(0));
    assert_eq!(grid.model.selected_indices(), vec![0]);

    // A full overlap refresh still honors a pending text edit and preserves a visible selection.
    grid.filter.text = "show".to_owned();
    grid.apply_quick_filter(&script);
    assert_eq!(visible(&grid), vec![2]);
    assert_eq!(grid.model.active_row(), Some(2));
    edit(&mut grid, &mut script, 250, 320, Some("show unsaved A"));
    assert_eq!(visible(&grid), vec![0, 2]);
    assert_eq!(grid.model.active_row(), Some(2));
    assert_eq!(grid.model.selected_indices(), vec![2]);
    assert_eq!(grid.model.row_count(), 3);
    assert_eq!(
        script
            .events()
            .map(|ev| (ev.start().as_cs(), ev.end().as_cs(), ev.text()))
            .collect::<Vec<_>>(),
        vec![(250, 320, "A"), (150, 250, "B"), (300, 400, "show C")],
    );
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
    assert_eq!(compute_text_cps(r"a\xb", 0, 100), 3);
    assert_eq!(compute_text_cps(r"a\b", 0, 100), 2);
    assert_eq!(compute_text_cps(r"a\", 0, 100), 1);
    assert_eq!(compute_text_cps(r"a\{\i1}b", 0, 100), 2);
    assert_eq!(compute_text_cps("Naozumi...", 0, 102), 6);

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
fn classic_light_has_no_left_bars_and_uses_clean_inframe_tint() {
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
    // t = 250 cs is inside both rows 0 (selected) and 1 (unselected -> clean Inframe tint).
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
    let inframe_bg = Color32::from_rgb(255, 253, 234);

    let mut found_num_bg = false;
    let mut found_inframe = false;
    for cs in &out.shapes {
        if let egui::Shape::Rect(r) = &cs.shape {
            if r.fill == num_bg || r.fill == num_bg_sel {
                found_num_bg = true;
            }
            if r.fill == inframe_bg {
                found_inframe = true;
            }
            assert!(
                !((r.fill == overlap_col || r.fill == focus_col)
                    && ((r.rect.width() - 2.5).abs() < 0.2 || (r.rect.width() - 5.0).abs() < 0.2)),
                "unexpected left-edge indicator bar in LineNumber column (W17-05): {r:?}"
            );
        }
    }
    assert!(found_num_bg, "Classic Light LineNumber bg must be painted");
    assert!(
        found_inframe,
        "unselected in-frame row must use clean Inframe tint"
    );
}

fn count_tex_meshes(shape: &Shape, tex: egui::TextureId, out: &mut usize) {
    match shape {
        Shape::Mesh(m) if m.texture_id == tex => *out += 1,
        Shape::Vec(v) => {
            for s in v {
                count_tex_meshes(s, tex, out);
            }
        }
        _ => {}
    }
}

fn max_menu_rect_width(shape: &Shape, x_min: f32, out_w: &mut f32) {
    match shape {
        Shape::Rect(r) if r.rect.left() >= x_min && r.rect.height() > 200.0 => {
            *out_w = out_w.max(r.rect.width());
        }
        Shape::Vec(v) => {
            for s in v {
                max_menu_rect_width(s, x_min, out_w);
            }
        }
        _ => {}
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w18_ui_13_14_context_menu_seven_clusters_icons_width_and_gating() {
    let script = sample_script(5);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let atlas_tex = egui::TextureId::Managed(77);

    let mut state = SubtitleGridState {
        smart_timing_enabled: false,
        context_menu_inner_w: 288.0,
        menu_icon_atlas: Some(atlas_tex),
        has_video: false,
        has_audio: false,
        is_second_sub: false,
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.click(0); // sel_count == 1

    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 760.0));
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

    let mut texts = Vec::new();
    let mut icon_quads = 0usize;
    for cs in &out.shapes {
        flatten_grid_texts(&cs.shape, &mut texts);
        count_tex_meshes(&cs.shape, atlas_tex, &mut icon_quads);
    }

    assert_eq!(
        icon_quads, 9,
        "all 9 MenuIcon entries in root 7-cluster menu must render left-gutter icons"
    );

    let find_text = |needle: &str| -> Option<Rect> {
        texts
            .iter()
            .find(|(_, _, t)| t == needle)
            .map(|(p, sz, _)| Rect::from_min_size(*p, *sz))
    };

    // Legacy items from W18-UI-13 / W18-UI-14 must NOT exist.
    for removed in [
        "Snap to Scene",
        "Jump to next speech",
        "HLouis",
        "This style is",
    ] {
        assert!(
            find_text(removed).is_none(),
            "removed context menu item {removed:?} must not render"
        );
    }

    // Verify all 7 clusters appear in exact top-to-bottom order (even with smart_timing_enabled=false).
    let expected_order = [
        cat.get("grid-ctx-insert-before")
            .unwrap_or("Insert (before)"),
        cat.get("grid-ctx-insert-after").unwrap_or("Insert (after)"),
        cat.get("grid-ctx-insert-smart")
            .unwrap_or("Insert (smart-timing)"),
        cat.get("grid-ctx-duplicate").unwrap_or("Duplicate Lines"),
        cat.get("grid-ctx-split-before")
            .unwrap_or("Split lines before current frame"),
        cat.get("grid-ctx-split-after")
            .unwrap_or("Split lines after current frame"),
        cat.get("grid-ctx-swap").unwrap_or("Swap Lines"),
        cat.get("grid-ctx-join-concat")
            .unwrap_or("Join (concatenate)"),
        cat.get("grid-ctx-join-first")
            .unwrap_or("Join (keep first)"),
        cat.get("grid-ctx-join-kara").unwrap_or("Join (as Karaoke)"),
        cat.get("grid-ctx-cont-start")
            .unwrap_or("Make times continuous (change start)"),
        cat.get("grid-ctx-cont-end")
            .unwrap_or("Make times continuous (change end)"),
        cat.get("grid-ctx-recombine").unwrap_or("Recombine Lines"),
        cat.get("grid-ctx-folding").unwrap_or("Folding"),
        cat.get("grid-ctx-quick-filter")
            .unwrap_or("Quick Filter..."),
        cat.get("grid-ctx-create-audio-clip")
            .unwrap_or("Create audio clip"),
        cat.get("grid-ctx-cut").unwrap_or("Cut Lines"),
        cat.get("grid-ctx-copy").unwrap_or("Copy Lines"),
        cat.get("grid-ctx-paste").unwrap_or("Paste Lines"),
        cat.get("grid-ctx-paste-over")
            .unwrap_or("Paste Lines Over..."),
        cat.get("grid-ctx-delete").unwrap_or("Delete Lines"),
    ];
    let dup_key_lbl = cat.get("grid-ctx-duplicate").unwrap_or("Duplicate Lines");
    let cont_key_lbl = cat
        .get("grid-ctx-cont-start")
        .unwrap_or("Make times continuous (change start)");
    let split_key_lbl = cat
        .get("grid-ctx-split-before")
        .unwrap_or("Split lines before current frame");
    let fold_key_lbl = cat.get("grid-ctx-folding").unwrap_or("Folding");
    let clip_key_lbl = cat
        .get("grid-ctx-create-audio-clip")
        .unwrap_or("Create audio clip");

    let mut prev_y = -1.0_f32;
    let mut cont_rect = None;
    let mut split_rect = None;
    let mut fold_rect = None;
    let mut clip_rect = None;
    for label in expected_order {
        let r = find_text(label)
            .unwrap_or_else(|| panic!("missing 7-cluster context menu label {label:?}"));
        assert!(
            r.top() > prev_y,
            "context menu item {label:?} (y={}) must appear below previous item (y={prev_y})",
            r.top()
        );
        prev_y = r.top();
        if label == cont_key_lbl {
            cont_rect = Some(r);
        } else if label == split_key_lbl {
            split_rect = Some(r);
        } else if label == fold_key_lbl {
            fold_rect = Some(r);
        } else if label == clip_key_lbl {
            clip_rect = Some(r);
        }
    }

    // Verify fixed context menu width matches state.context_menu_inner_w (288 px + frame border <= ~302).
    let mut max_menu_rect_w = 0.0_f32;
    for cs in &out.shapes {
        max_menu_rect_width(&cs.shape, 50.0, &mut max_menu_rect_w);
    }
    assert!(
        (288.0..=306.0).contains(&max_menu_rect_w),
        "context menu width must honor context_menu_inner_w=288, got {max_menu_rect_w}"
    );

    // Disabled items (sel_count==1, has_video=false, has_audio=false) must emit None on click.
    for disabled in [
        cont_rect.expect("cont_rect"),
        split_rect.expect("split_rect"),
        clip_rect.expect("clip_rect"),
    ] {
        let (_, emitted) = run_grid_frame(
            &ctx,
            screen,
            click_events(disabled.center(), egui::PointerButton::Primary),
            &script,
            &mut state,
            None,
            &pal,
            &cat,
        );
        assert_eq!(emitted, None, "disabled context menu row must not fire");
    }

    // Re-open menu on a row inside an active fold and hover/click "Folding" -> "Toggle Fold".
    state.model.click(0);
    state.model.shift_click(1);
    assert!(
        state.model.create_fold_from_selection(),
        "test fixture must create fold on rows 0..=1 before clicking Toggle Fold"
    );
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
    let fold_r = fold_rect.expect("fold_rect");
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerMoved(fold_r.center())],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let (sub_out, _) = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerMoved(fold_r.center())],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let mut sub_texts = Vec::new();
    for cs in &sub_out.shapes {
        flatten_grid_texts(&cs.shape, &mut sub_texts);
    }
    let toggle_fold_rect = sub_texts
        .iter()
        .find(|(_, _, t)| t == "Toggle Fold")
        .map(|(p, sz, _)| Rect::from_min_size(*p, *sz))
        .expect("Folding submenu must reveal Toggle Fold");
    let (_, fold_act) = run_grid_frame(
        &ctx,
        screen,
        click_events(toggle_fold_rect.center(), egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(fold_act, Some(GridAction::Command("grid/fold/toggle")));
    // Let egui process the popup-dismissal frame before the next right-click.
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // With has_audio=true & is_second_sub=false, Create audio clip works and closes the menu.
    state.has_audio = true;
    state.has_video = true;
    state.is_second_sub = false;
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
    let (out_audio, _) =
        run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let mut audio_texts = Vec::new();
    for cs in &out_audio.shapes {
        flatten_grid_texts(&cs.shape, &mut audio_texts);
    }
    let clip_pos = audio_texts
        .iter()
        .find(|(_, _, t)| t == clip_key_lbl)
        .map_or_else(
            || {
                panic!(
                    "context menu missing {clip_key_lbl:?} after reopen; context_menu_row={:?}, texts={:?}",
                    state.context_menu_row,
                    audio_texts.iter().map(|(_, _, t)| t.as_str()).collect::<Vec<_>>()
                )
            },
            |(p, sz, _)| Rect::from_min_size(*p, *sz).center(),
        );
    let (_, audio_clip_act) = run_grid_frame(
        &ctx,
        screen,
        click_events(clip_pos, egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(
        audio_clip_act,
        Some(GridAction::Command("audio/save/clip")),
        "Create audio clip must fire when has_audio && sel_count>=1 && !is_second_sub"
    );
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // With is_second_sub=true, Create audio clip is disabled (emits None), while Duplicate Lines still works.
    state.is_second_sub = true;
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
    let (out_sec, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let mut sec_texts = Vec::new();
    for cs in &out_sec.shapes {
        flatten_grid_texts(&cs.shape, &mut sec_texts);
    }
    let clip_pos_sec = sec_texts
        .iter()
        .find(|(_, _, t)| t == clip_key_lbl)
        .map(|(p, sz, _)| Rect::from_min_size(*p, *sz).center())
        .expect("Create audio clip label present while disabled in SecondSub");
    let dup_pos_sec = sec_texts
        .iter()
        .find(|(_, _, t)| t == dup_key_lbl)
        .map(|(p, sz, _)| Rect::from_min_size(*p, *sz).center())
        .expect("Duplicate Lines label present");
    let (_, second_clip_act) = run_grid_frame(
        &ctx,
        screen,
        click_events(clip_pos_sec, egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(
        second_clip_act, None,
        "Create audio clip disabled in SecondSub"
    );

    let (_, dup_act) = run_grid_frame(
        &ctx,
        screen,
        click_events(dup_pos_sec, egui::PointerButton::Primary),
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(dup_act, Some(GridAction::Command("edit/line/duplicate")));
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

    // Warm up until ScrollArea's startup scrollbar fade settles cleanly.
    for _ in 0..20 {
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        if !ctx.has_requested_repaint() {
            break;
        }
    }
    assert!(
        !ctx.has_requested_repaint(),
        "grid failed to settle idle: {:?}",
        ctx.repaint_causes()
    );
    assert!(state.spell.last_visible_range.contains(&0));

    // Press End -> settles at bottom row 4999 in one frame with zero widget/grid/ScrollArea repaints.
    let end_key = vec![egui::Event::Key {
        key: Key::End,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (_, act_end) = run_grid_frame(&ctx, screen, end_key, &script, &mut state, None, &pal, &cat);
    assert_eq!(
        act_end,
        Some(GridAction::SelectionChanged { active: Some(4999) })
    );
    assert!(
        state.spell.last_visible_range.contains(&4999),
        "End key must bring last row into view immediately, got {:?}",
        state.spell.last_visible_range
    );
    // Advance one idle pass so egui swaps Frame N's `causes` into `ctx.repaint_causes()`.
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let end_causes = ctx.repaint_causes();
    assert!(
        end_causes.iter().all(|c| c.file.ends_with("context.rs")),
        "Key::End queued unexpected widget/grid/ScrollArea repaint: {end_causes:?}"
    );
    for _ in 0..4 {
        if !ctx.has_requested_repaint() {
            break;
        }
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    }
    assert!(!ctx.has_requested_repaint());

    // Press Home -> settles back at row 0 in one frame with zero widget/grid/ScrollArea repaints.
    let home_key = vec![egui::Event::Key {
        key: Key::Home,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (_, act_home) = run_grid_frame(
        &ctx, screen, home_key, &script, &mut state, None, &pal, &cat,
    );
    assert_eq!(
        act_home,
        Some(GridAction::SelectionChanged { active: Some(0) })
    );
    assert!(
        state.spell.last_visible_range.contains(&0),
        "Home key must bring first row into view immediately, got {:?}",
        state.spell.last_visible_range
    );
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let home_causes = ctx.repaint_causes();
    assert!(
        home_causes.iter().all(|c| c.file.ends_with("context.rs")),
        "Key::Home queued unexpected widget/grid/ScrollArea repaint: {home_causes:?}"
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
    // Visible columns on sample_script: LineNumber (38.0), Start (74.0), End (74.0), Cps (38.0), Style (78.66), Text.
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
fn last_visible_text_column_stretches_to_fill_avail_w() {
    let mut state = SubtitleGridState::default();
    let text_idx = SubtitleGridState::column_index(GridColumn::Text);
    state.column_widths[text_idx] = 463.0;
    let mut vis = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let n = crate::render::compute_vis_cols_for_test(&state, 1280.0, false, &mut vis);
    let text_col = vis[..n]
        .iter()
        .find(|(c, _, _, _)| *c == GridColumn::Text)
        .expect("Text column visible");
    assert!(
        ((text_col.2 + text_col.3) - 1280.0).abs() < 1e-3,
        "Text column must fill remaining grid width when Second is hidden: {text_col:?}"
    );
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

#[test]
#[allow(clippy::too_many_lines)]
fn overflowing_ascii_and_non_ascii_cells_do_not_fragment_batches_per_row() {
    let mut ascii_script = ScriptFile::new_default();
    let sec = ascii_script.ensure_events_section_mut();
    for i in 0..100u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 90),
                format!(
                    r"{{\an5}}Overflowing ASCII subtitle dialogue line number #{i} that easily exceeds full stretched 1280 logical pixel grid width when repeated for overflow verification across the viewport edge"
                ),
            ),
        );
    }

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&ascii_script);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 420.0));

    let clip_runs = |shapes: &[egui::epaint::ClippedShape]| -> usize {
        let mut runs = 0usize;
        let mut prev: Option<Rect> = None;
        for cs in shapes {
            if prev != Some(cs.clip_rect) {
                runs += 1;
                prev = Some(cs.clip_rect);
            }
        }
        runs
    };
    let visit_texts = |shapes: &[egui::epaint::ClippedShape],
                       f: &mut dyn FnMut(Rect, &egui::epaint::TextShape)| {
        fn walk(clip: Rect, shape: &Shape, f: &mut dyn FnMut(Rect, &egui::epaint::TextShape)) {
            match shape {
                Shape::Text(ts) => f(clip, ts),
                Shape::Vec(v) => {
                    for s in v {
                        walk(clip, s, f);
                    }
                }
                _ => {}
            }
        }
        for cs in shapes {
            walk(cs.clip_rect, &cs.shape, f);
        }
    };

    // Frame 1: warm up scroll viewport; Frame 2: Key::End cold-scrolls to bottom rows so
    // `fast_ascii` renders all visible Text rows and stops cleanly at col_w without per-row clips.
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &ascii_script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let end_key = vec![egui::Event::Key {
        key: Key::End,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (out_ascii, _) = run_grid_frame(
        &ctx,
        screen,
        end_key,
        &ascii_script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let ascii_runs = clip_runs(&out_ascii.shapes);
    assert!(
        ascii_runs <= 8,
        "overflowing ASCII cells fragmented painter into {ascii_runs} clip runs (expected O(1) <= 8)"
    );
    let mut vis = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let n = crate::render::compute_vis_cols_for_test(&state, 1280.0 - 16.0, false, &mut vis);
    let (_, _, text_x_rel, text_w) = vis[..n]
        .iter()
        .copied()
        .find(|c| c.0 == GridColumn::Text)
        .expect("Text column visible");
    let text_col_left = 8.0 + text_x_rel;
    let text_col_right = text_col_left + text_w;
    let mut checked_ascii_glyphs = 0usize;
    visit_texts(&out_ascii.shapes, &mut |_clip, ts| {
        if ts.pos.y > 30.0 && ts.pos.x > text_col_left + 1.0 {
            checked_ascii_glyphs += 1;
            assert!(
                ts.pos.x + ts.galley.size().x <= text_col_right + 1.0,
                "ASCII glyph overflowed Text column right edge: {} + {} > {}",
                ts.pos.x,
                ts.galley.size().x,
                text_col_right
            );
        }
    });
    assert!(
        checked_ascii_glyphs > 20,
        "expected overflowing ASCII glyphs to be painted"
    );

    // Non-ASCII overflowing rows (Galley path) must batch into one column clip instead of 1/row.
    let mut non_ascii_script = ScriptFile::new_default();
    let nsec = non_ascii_script.ensure_events_section_mut();
    for i in 0..100u32 {
        nsec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 90),
                format!(
                    "Phụ đề tiếng Việt rất dài vượt quá toàn bộ chiều rộng lưới một nghìn hai trăm tám mươi pixel ở dòng số #{i} (Ầ, ữ, ỗ) lặp lại nhiều lần để bảo đảm vượt xa mép phải của cột Text khi giãn toàn bộ chiều rộng bảng phụ đề"
                ),
            ),
        );
    }
    state.sync_from_script(&non_ascii_script);
    let (out_non_ascii, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &non_ascii_script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let non_ascii_runs = clip_runs(&out_non_ascii.shapes);
    assert!(
        non_ascii_runs <= ascii_runs + 2,
        "overflowing non-ASCII cells fragmented painter into {non_ascii_runs} clip runs (ascii={ascii_runs})"
    );
    let mut checked_non_ascii = 0usize;
    visit_texts(&out_non_ascii.shapes, &mut |clip, ts| {
        if ts.pos.y > 30.0 && ts.pos.x > text_col_left + 1.0 {
            checked_non_ascii += 1;
            assert!(
                clip.max.x <= text_col_right + 1.0,
                "non-ASCII galley clip rect missed Text column edge: {} > {}",
                clip.max.x,
                text_col_right
            );
        }
    });
    assert!(
        checked_non_ascii >= 10,
        "expected non-ASCII overflowing rows"
    );
}

#[test]
fn all_column_headers_are_left_aligned_at_hx_plus_4() {
    let mut script = ScriptFile::new_default();
    let mut ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(300),
        "Header alignment test line",
    );
    ev.set_layer(2);
    ev.set_name("Alice".to_owned());
    ev.set_effect("fx".to_owned());
    script
        .ensure_events_section_mut()
        .set_entries(vec![EventEntry::Event(ev)]);

    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.model.columns.layer = true;
    state.model.columns.actor = true;
    state.model.columns.effect = true;
    state.model.columns.margin_l = true;
    state.model.columns.margin_r = true;
    state.model.columns.margin_v = true;
    state.model.columns.cps = true;
    state.sync_from_script(&script);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 320.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut header_positions: Vec<(String, f32, f32)> = Vec::new();
    let header_max_y = 8.0 + state.row_height;
    let mut stack: Vec<&Shape> = out.shapes.iter().map(|cs| &cs.shape).collect();
    while let Some(s) = stack.pop() {
        match s {
            Shape::Text(ts) if ts.pos.y < header_max_y => {
                header_positions.push((ts.galley.job.text.clone(), ts.pos.x, ts.galley.size().x));
            }
            Shape::Vec(v) => stack.extend(v.iter()),
            _ => {}
        }
    }

    let mut vis = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let n = crate::render::compute_vis_cols_for_test(&state, 1280.0 - 16.0, false, &mut vis);
    assert!(n >= 5, "expected multiple visible columns");

    let header_left = 8.0; // CentralPanel inner margin
    for &(col, _, x_rel, col_w) in &vis[..n] {
        let lbl = cat
            .get(SubtitleGridState::column_header_key(col))
            .unwrap_or("Second");
        let (found_x, found_w) = header_positions
            .iter()
            .find(|(txt, _, _)| txt == lbl)
            .map_or_else(
                || panic!("missing header text for column {col:?} ({lbl:?})"),
                |(_, x, w)| (*x, *w),
            );
        if matches!(col, GridColumn::Start | GridColumn::End) {
            let center_x = found_x + found_w * 0.5;
            let expected_cx = header_left + x_rel + col_w * 0.5;
            assert!(
                (center_x - expected_cx).abs() < 1.5,
                "column {col:?} ({lbl}) header not centered: got cx={center_x}, expected {expected_cx}"
            );
        } else {
            let expected_x = header_left + x_rel + 4.0;
            assert!(
                (found_x - expected_x).abs() < 0.1,
                "column {col:?} ({lbl}) header not left-aligned: got x={found_x}, expected hx+4={expected_x}"
            );
        }
    }
}

#[test]
fn default_column_widths_match_w9_specs() {
    let state = SubtitleGridState::default();
    let ln = state.column_widths[SubtitleGridState::column_index(GridColumn::LineNumber)];
    let cps = state.column_widths[SubtitleGridState::column_index(GridColumn::Cps)];
    let style = state.column_widths[SubtitleGridState::column_index(GridColumn::Style)];
    let actor = state.column_widths[SubtitleGridState::column_index(GridColumn::Actor)];
    let effect = state.column_widths[SubtitleGridState::column_index(GridColumn::Effect)];
    assert!((ln - 38.0).abs() < f32::EPSILON, "LineNumber={ln}");
    assert!((cps - 38.0).abs() < f32::EPSILON, "Cps={cps}");
    assert!((style - 78.66).abs() < f32::EPSILON, "Style={style}");
    assert!((actor - 78.66).abs() < f32::EPSILON, "Actor={actor}");
    assert!((effect - 78.66).abs() < f32::EPSILON, "Effect={effect}");
}

#[test]
fn quick_filter_and_context_menu_localize_vi_and_sync_row_text_only_skips_overlap() {
    let mut script = sample_script(3);
    let ev0 = script.events().next().expect("ev0").clone();
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);

    // sync_row_text_only updates display text in O(1) without rewriting row timing.
    let mut ev_mod = ev0;
    ev_mod.set_text("Updated line text".to_owned());
    script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("mut0")
        .set_text("Updated line text".to_owned());
    state.sync_row_text_only(0, &ev_mod, ev_mod.text());
    assert_eq!(state.row_display_text(0), Some("Updated line text"));

    // Quick filter + right-click context menu render Vietnamese labels when Locale::Vi.
    state.filter.open = true;
    let pal = theme::palette(ThemeSpec::Dark);
    let cat_vi = Catalog::for_locale(Locale::Vi);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0));
    let (out_filter, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );
    let painted: Vec<String> = out_filter
        .shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            Shape::Text(t) => Some(t.galley.job.text.clone()),
            _ => None,
        })
        .collect();
    if let Some(vi_lbl) = cat_vi.get("grid-filter-overlaps") {
        assert!(
            painted.iter().any(|p| p == vi_lbl),
            "missing VI quick filter label {vi_lbl:?}"
        );
    }

    // Right-click row 0 -> menu uses VI labels.
    let click_pos = Pos2::new(100.0, 60.0);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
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
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );
    let (out_ctx, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );
    let ctx_texts: Vec<String> = out_ctx
        .shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            Shape::Text(t) => Some(t.galley.job.text.clone()),
            _ => None,
        })
        .collect();
    if let Some(vi_ins) = cat_vi.get("grid-ctx-insert-before") {
        assert!(
            ctx_texts.iter().any(|p| p == vi_ins),
            "missing VI grid context item {vi_ins:?}"
        );
    }
}

#[test]
fn typing_and_clearing_actor_or_effect_immediately_auto_hides_columns() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "Line 1"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(200), "Line 2"),
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(!state.is_column_shown(GridColumn::Actor));
    assert!(!state.is_column_shown(GridColumn::Layer));
    assert!(!state.is_column_shown(GridColumn::Effect));
    assert!(!state.is_column_shown(GridColumn::MarginL));
    assert!(!state.is_column_shown(GridColumn::MarginR));
    assert!(!state.is_column_shown(GridColumn::MarginV));

    // Type Actor on row 0 -> Actor appears immediately; Layer stays auto-hidden.
    let mut ev0 = script.events().next().expect("ev0").clone();
    ev0.set_name("Alice".to_owned());
    state.sync_row(0, &ev0);
    assert!(state.is_column_shown(GridColumn::Actor));
    assert!(!state.is_column_shown(GridColumn::Layer));

    // Add Actor + Effect + Layer + MarginL on row 1 (Actor count 1 -> 2).
    let mut ev1 = script.events().nth(1).expect("ev1").clone();
    ev1.set_name("Bob".to_owned());
    ev1.set_effect("fx".to_owned());
    ev1.set_layer(3);
    ev1.set_margin_l(24);
    state.sync_row(1, &ev1);
    assert!(state.is_column_shown(GridColumn::Actor));
    assert!(state.is_column_shown(GridColumn::Effect));
    assert!(state.is_column_shown(GridColumn::Layer));
    assert!(state.is_column_shown(GridColumn::MarginL));

    // Clear Actor on row 0 (count 2 -> 1): Actor stays visible while row 1 still has "Bob".
    ev0.set_name(String::new());
    state.sync_row(0, &ev0);
    assert!(state.is_column_shown(GridColumn::Actor));

    // Clear Actor on row 1 (count 1 -> 0): Actor auto-hides immediately!
    ev1.set_name(String::new());
    state.sync_row(1, &ev1);
    assert!(!state.is_column_shown(GridColumn::Actor));
    assert!(state.is_column_shown(GridColumn::Layer));

    // Clear Effect / Layer / MarginL on row 1: Layer, Effect, and MarginL all auto-hide immediately
    // while keeping their ColumnVisibility preference enabled.
    ev1.set_effect(String::new());
    ev1.set_layer(0);
    ev1.set_margin_l(0);
    state.sync_row(1, &ev1);
    assert!(!state.is_column_shown(GridColumn::Layer));
    assert!(!state.is_column_shown(GridColumn::Effect));
    assert!(!state.is_column_shown(GridColumn::MarginL));
    assert!(state.model.columns.effect);
    assert!(state.model.columns.margin_l);

    ev1.set_effect("fx".to_owned());
    state.sync_row(1, &ev1);
    assert!(state.is_column_shown(GridColumn::Effect));
    state.model.columns.effect = false;
    assert!(!state.is_column_shown(GridColumn::Effect));
}

#[test]
fn grid_header_height_matches_row_height_and_centers_text() {
    fn collect_galleys(shape: &Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(ts) => {
                let rect = Rect::from_min_size(ts.pos, ts.galley.size());
                out.push((ts.galley.job.text.clone(), rect));
            }
            Shape::Vec(v) => {
                for s in v {
                    collect_galleys(s, out);
                }
            }
            _ => {}
        }
    }

    let script = sample_script(20);
    let mut state = SubtitleGridState {
        row_height: 24.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 320.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    // Header starts at y = 8.0 (CentralPanel default top margin) with height = 1.0 * row_height.
    let header_top = 8.0_f32;
    let header_center_y = header_top + state.row_height * 0.5;
    let mut header_start_rect_y = None;
    let mut walk_fn = Vec::new();
    for cs in &out.shapes {
        collect_galleys(&cs.shape, &mut walk_fn);
    }
    for (txt, rect) in &walk_fn {
        if txt == "Start" && rect.top() < header_top + state.row_height {
            header_start_rect_y = Some(rect.center().y);
            break;
        }
    }
    let start_cy = header_start_rect_y.expect("Start column header galley rendered");
    assert!(
        (start_cy - header_center_y).abs() < 1.5,
        "header text center {start_cy} should match 1.0*H header center {header_center_y}"
    );
}

fn collect_grid_text_positions(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Pos2)> {
    fn walk(shape: &Shape, out: &mut Vec<(String, Pos2)>) {
        match shape {
            Shape::Text(ts) => out.push((ts.galley.job.text.clone(), ts.pos)),
            Shape::Vec(v) => {
                for s in v {
                    walk(s, out);
                }
            }
            _ => {}
        }
    }
    let mut out = Vec::new();
    for cs in shapes {
        walk(&cs.shape, &mut out);
    }
    out
}

#[test]
fn actor_and_effect_headers_and_cells_left_align_flush_at_78_66_width() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..90u32 {
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(i * 100),
            AssTime::from_cs(i * 100 + 80),
            format!("line body {i}"),
        );
        ev.set_name("Zebra".to_owned());
        ev.set_effect("Quartz".to_owned());
        sec.insert_event(i as usize, ev);
    }

    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    assert!(
        (state.column_widths[SubtitleGridState::column_index(GridColumn::Style)] - 78.66).abs()
            < f32::EPSILON
    );
    assert!(
        (state.column_widths[SubtitleGridState::column_index(GridColumn::Actor)] - 78.66).abs()
            < f32::EPSILON
    );
    assert!(
        (state.column_widths[SubtitleGridState::column_index(GridColumn::Effect)] - 78.66).abs()
            < f32::EPSILON
    );

    let mut vis = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let n = crate::render::compute_vis_cols_for_test(&state, 1280.0 - 16.0, false, &mut vis);
    let (_, _, actor_x_rel, actor_w) = vis[..n]
        .iter()
        .copied()
        .find(|c| c.0 == GridColumn::Actor)
        .expect("Actor column visible");
    let (_, _, effect_x_rel, effect_w) = vis[..n]
        .iter()
        .copied()
        .find(|c| c.0 == GridColumn::Effect)
        .expect("Effect column visible");
    assert!((actor_w - 78.66).abs() < 1e-4);
    assert!((effect_w - 78.66).abs() < 1e-4);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 320.0));

    // Frame 1: warm shaped Galley cells match header left edge identically (+4.0).
    let (out_warm, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let warm_texts = collect_grid_text_positions(&out_warm.shapes);
    let header_max_y = 8.0 + state.row_height;
    let find_x = |texts: &[(String, Pos2)], header: bool, needle: &str| -> f32 {
        texts
            .iter()
            .find(|(t, p)| {
                (if header {
                    p.y < header_max_y
                } else {
                    p.y >= header_max_y
                }) && t == needle
            })
            .unwrap_or_else(|| panic!("missing text {needle:?} (header={header})"))
            .1
            .x
    };
    let actor_hdr_x = find_x(
        &warm_texts,
        true,
        cat.get("grid-col-actor").unwrap_or("Actor"),
    );
    let effect_hdr_x = find_x(
        &warm_texts,
        true,
        cat.get("grid-col-effect").unwrap_or("Effect"),
    );
    let actor_cell_x = find_x(&warm_texts, false, "Zebra");
    let effect_cell_x = find_x(&warm_texts, false, "Quartz");
    assert!((actor_hdr_x - (8.0 + actor_x_rel + 4.0)).abs() < 0.1);
    assert!((effect_hdr_x - (8.0 + effect_x_rel + 4.0)).abs() < 0.1);
    assert!((actor_cell_x - actor_hdr_x).abs() < 0.1);
    assert!((effect_cell_x - effect_hdr_x).abs() < 0.1);

    // Frame 2: cold scroll jump via Key::End exercises `fast_ascii::push_plain_ascii` at exact +4.0.
    let end_key = vec![egui::Event::Key {
        key: Key::End,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }];
    let (out_cold, _) =
        run_grid_frame(&ctx, screen, end_key, &script, &mut state, None, &pal, &cat);
    let cold_texts = collect_grid_text_positions(&out_cold.shapes);
    assert!((find_x(&cold_texts, false, "Z") - actor_hdr_x).abs() < 0.1);
    assert!((find_x(&cold_texts, false, "Q") - effect_hdr_x).abs() < 0.1);
}

#[test]
fn selected_row_has_zero_gap_below_header_and_fills_edge_to_edge() {
    let script = sample_script(5);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);

    let collect_rects = |shapes: &[egui::epaint::ClippedShape]| -> Vec<egui::epaint::RectShape> {
        fn walk(shape: &Shape, out: &mut Vec<egui::epaint::RectShape>) {
            match shape {
                Shape::Rect(r) => out.push(r.clone()),
                Shape::Vec(v) => {
                    for s in v {
                        walk(s, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    };

    for ppp in [1.0_f32, 1.25_f32] {
        let mut state = SubtitleGridState::default();
        state.sync_from_script(&script);
        state.model.click(0);

        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        ctx.set_pixels_per_point(ppp);
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 260.0));
        // Uses CentralPanel::default() (with default non-zero item_spacing) so show_subtitle_grid
        // itself guarantees 0.0 gap below header.
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let rects = collect_rects(&out.shapes);

        let header = rects
            .iter()
            .find(|r| r.fill == Color32::from_rgb(165, 207, 231))
            .expect("header bg")
            .rect;
        let row0 = rects
            .iter()
            .find(|r| r.fill == Color32::from_rgb(206, 255, 231))
            .expect("selected row 0 bg")
            .rect;
        let row1 = rects
            .iter()
            .find(|r| {
                r.rect.width() > 300.0
                    && (r.fill == Color32::from_rgb(255, 253, 234) || r.fill == Color32::WHITE)
            })
            .expect("row 1 bg")
            .rect;
        let num_sel = rects
            .iter()
            .find(|r| r.fill == Color32::from_rgb(156, 226, 180))
            .expect("selected LineNumber bg")
            .rect;
        let focus = rects
            .iter()
            .find(|r| {
                r.fill == Color32::TRANSPARENT
                    && r.stroke.color == rgba(pal.focus_ring)
                    && r.stroke.width > 0.0
            })
            .expect("active focus border");

        assert!(
            (row0.top() - snap_px(header.bottom(), ppp)).abs() < 1e-4,
            "ppp={ppp}: row0 top {} separated from header bottom divider {}",
            row0.top(),
            snap_px(header.bottom(), ppp)
        );
        assert!(
            (row1.top() - row0.bottom()).abs() < 1e-4,
            "ppp={ppp}: seam between row0 bottom {} and row1 top {}",
            row0.bottom(),
            row1.top()
        );
        assert!((row0.left() - header.left()).abs() < 1e-4);
        assert!((row0.right() - header.right()).abs() < 1e-4);
        assert!((num_sel.top() - row0.top()).abs() < 1e-4);
        assert!((num_sel.bottom() - row0.bottom()).abs() < 1e-4);
        assert_eq!(focus.stroke_kind, egui::StrokeKind::Middle);
        assert!((focus.stroke.width - (1.0 / ppp)).abs() < 1e-5);
        assert!((focus.rect.top() - snap_px(row0.top(), ppp)).abs() < 1e-4);
        assert!((focus.rect.bottom() - snap_px(row0.bottom(), ppp)).abs() < 1e-4);
    }
}

#[test]
fn dark_comment_rows_meet_high_contrast_on_comment_bg() {
    for spec in [
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 100,
        },
    ] {
        let pal = theme::palette(spec);
        let comment_fg = crate::render::dark_comment_text_color(&pal);
        let comment_rgba = theme::Rgba8::rgb(comment_fg.r(), comment_fg.g(), comment_fg.b());
        let ratio = theme::contrast(comment_rgba, pal.grid_comment_bg);
        let min_ratio = if matches!(spec, ThemeSpec::Dark) {
            7.5
        } else {
            6.5
        };
        assert!(
            ratio >= min_ratio,
            "{spec:?}: dark comment contrast {ratio:.2} < {min_ratio}"
        );
        assert_ne!(
            comment_fg,
            rgba(pal.text_primary),
            "{spec:?}: comment text must stay visually distinct from Dialogue text_primary"
        );
    }

    // Verify rendered Comment row paints `grid_comment_bg` and `dark_comment_text_color`.
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "Dialogue line"),
    );
    let mut comment_ev = AssEvent::dialogue(
        AssTime::from_cs(100),
        AssTime::from_cs(200),
        "Comment template line",
    );
    comment_ev.set_kind(EventKind::Comment);
    sec.insert_event(1, comment_ev);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.click(0);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut has_bg = false;
    let mut has_text = false;
    let expected_bg = rgba(pal.grid_comment_bg);
    let expected_text = crate::render::dark_comment_text_color(&pal);
    let mut stack: Vec<&Shape> = out.shapes.iter().map(|cs| &cs.shape).collect();
    while let Some(s) = stack.pop() {
        match s {
            Shape::Rect(r) if r.fill == expected_bg => has_bg = true,
            Shape::Text(ts)
                if ts.galley.job.text == "Comment template line"
                    && ts.fallback_color == expected_text =>
            {
                has_text = true;
            }
            Shape::Vec(v) => stack.extend(v.iter()),
            _ => {}
        }
    }
    assert!(has_bg, "Dark comment row bg must be painted");
    assert!(
        has_text,
        "Dark comment row must render with dark_comment_text_color"
    );
}

#[test]
fn aqua_splash_grid_uses_palette_selection_header_and_contrast_safe_text() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "Selected \u{00C2}qua",
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(300), AssTime::from_cs(500), "Row Two"),
    );

    let mut state = SubtitleGridState {
        classic_light_colors: false,
        header_bg_override: Some(Color32::from_rgb(0xBB, 0xE4, 0xE6)),
        line_num_bg_override: Some(Color32::from_rgb(0xE2, 0xE9, 0xC5)),
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.set_selection(Some(0), &[0]);

    let pal = theme::palette(ThemeSpec::AquaSplash);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // W22 (G1): Aqua Splash now selects with a light teal fill and dark navy ink (baseline D10 /
    // D11); the old "== text_primary, != selection_text" check only stood for "dark ink on a light
    // selection" under the previous dark-teal palette. Assert that meaning on what is painted.
    let mut has_hdr = false;
    let mut has_line_num = false;
    let mut sel_row_fill: Option<Color32> = None;
    let mut sel_text_col: Option<Color32> = None;
    let mut stack: Vec<&Shape> = out.shapes.iter().map(|cs| &cs.shape).collect();
    while let Some(shape) = stack.pop() {
        match shape {
            Shape::Rect(r) => {
                if r.fill == Color32::from_rgb(0xBB, 0xE4, 0xE6) {
                    has_hdr = true;
                } else if r.fill == Color32::from_rgb(0xE2, 0xE9, 0xC5) {
                    has_line_num = true;
                } else if r.fill == rgba(pal.grid_active_bg) || r.fill == rgba(pal.grid_selected_bg)
                {
                    sel_row_fill = Some(r.fill);
                }
            }
            Shape::Text(t) if t.galley.text() == "Selected \u{00C2}qua" => {
                sel_text_col = Some(t.override_text_color.unwrap_or(t.fallback_color));
            }
            Shape::Vec(v) => stack.extend(v.iter()),
            _ => {}
        }
    }
    assert!(has_hdr, "AquaSplash header #BBE4E6 must paint");
    assert!(has_line_num, "AquaSplash line number #E2E9C5 must paint");
    let fill = sel_row_fill.expect("AquaSplash active/selected row fill must paint");
    let ink = sel_text_col.expect("selected row text must paint");
    let to8 = |c: Color32| theme::Rgba8::rgb(c.r(), c.g(), c.b());
    let ink_lum = theme::relative_luminance(to8(ink));
    assert!(
        ink_lum < 0.2,
        "light grid selection bg must pair with dark ink, got {ink:?} (lum {ink_lum:.3})"
    );
    let c = theme::contrast(to8(ink), to8(fill));
    assert!(
        c >= 7.0,
        "selected row ink {ink:?} on painted fill {fill:?} is {c:.2}:1 < 7:1"
    );
    assert_eq!(
        ink,
        rgba(pal.selection_text),
        "selected row ink must be the palette selection ink (render.rs selected-row path)"
    );
}

#[test]
fn dark_theme_custom_header_and_line_num_overrides_maintain_wcag_aa_contrast() {
    let script = sample_script(2);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 220.0));

    for (hdr_bg, num_bg) in [
        (
            Color32::from_rgb(0xD8, 0xE8, 0xF8),
            Color32::from_rgb(0xDC, 0xEC, 0xD2),
        ),
        (
            Color32::from_rgb(0x18, 0x20, 0x2C),
            Color32::from_rgb(0x14, 0x1A, 0x24),
        ),
    ] {
        let hdr_ink = contrast_ink_for_fill(hdr_bg, &pal);
        let num_ink = contrast_ink_for_fill(num_bg, &pal);
        assert!(
            theme::contrast(
                theme::Rgba8::rgb(hdr_bg.r(), hdr_bg.g(), hdr_bg.b()),
                theme::Rgba8::rgb(hdr_ink.r(), hdr_ink.g(), hdr_ink.b()),
            ) >= 4.5
        );
        assert!(
            theme::contrast(
                theme::Rgba8::rgb(num_bg.r(), num_bg.g(), num_bg.b()),
                theme::Rgba8::rgb(num_ink.r(), num_ink.g(), num_ink.b()),
            ) >= 4.5
        );

        let mut state = SubtitleGridState {
            classic_light_colors: false,
            header_bg_override: Some(hdr_bg),
            line_num_bg_override: Some(num_bg),
            ..Default::default()
        };
        state.sync_from_script(&script);
        state.model.set_selection(Some(0), &[0]);
        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

        let mut stack: Vec<&Shape> = out.shapes.iter().map(|cs| &cs.shape).collect();
        let mut checked_hdr_text = false;
        let mut checked_num_text = false;
        while let Some(shape) = stack.pop() {
            match shape {
                Shape::Text(t) if t.galley.text() == "#" => {
                    let fg = t.override_text_color.unwrap_or(t.fallback_color);
                    let c = theme::contrast(
                        theme::Rgba8::rgb(hdr_bg.r(), hdr_bg.g(), hdr_bg.b()),
                        theme::Rgba8::rgb(fg.r(), fg.g(), fg.b()),
                    );
                    assert!(
                        c >= 4.5,
                        "header '#' contrast too low: {c:.2} on {hdr_bg:?}"
                    );
                    checked_hdr_text = true;
                }
                Shape::Text(t) if t.galley.text() == "2" => {
                    let fg = t.override_text_color.unwrap_or(t.fallback_color);
                    let c = theme::contrast(
                        theme::Rgba8::rgb(num_bg.r(), num_bg.g(), num_bg.b()),
                        theme::Rgba8::rgb(fg.r(), fg.g(), fg.b()),
                    );
                    assert!(
                        c >= 4.5,
                        "line number '2' contrast too low: {c:.2} on {num_bg:?}"
                    );
                    checked_num_text = true;
                }
                Shape::Vec(v) => stack.extend(v.iter()),
                _ => {}
            }
        }
        assert!(checked_hdr_text && checked_num_text);
    }
}

#[test]
fn selected_and_active_second_sub_column_contrast_across_all_themes() {
    let script = sample_script(2);
    let mut second_script = ScriptFile::new_default();
    let sec = second_script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(120), "Matched Sec"),
    );
    let second_doc = second_sub::SecondSubController::from_script(
        second_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );

    let themes = [
        ThemeSpec::Light,
        ThemeSpec::Dark,
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Light,
            strength: 60,
        },
        ThemeSpec::EyeComfort {
            base: theme::BaseTheme::Dark,
            strength: 60,
        },
        ThemeSpec::AquaSplash,
    ];
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(920.0, 220.0));

    for spec in themes {
        let pal = theme::palette(spec);
        for row_bg in [pal.grid_active_bg, pal.grid_selected_bg] {
            let row_c32 = rgba(row_bg);
            for matched in [true, false] {
                let fg = contrast_second_sub_col(row_c32, matched, &pal);
                let c = theme::contrast(row_bg, theme::Rgba8::rgb(fg.r(), fg.g(), fg.b()));
                assert!(
                    c >= 4.5,
                    "Second-sub contrast failed on {spec:?} matched={matched}: {c:.2}"
                );
            }
        }

        let mut state = SubtitleGridState {
            classic_light_colors: false,
            ..Default::default()
        };
        state.model.columns.second = true;
        state.sync_from_script(&script);
        state.model.set_selection(Some(0), &[0, 1]);
        let run_sec_frame = |st: &mut SubtitleGridState| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_subtitle_grid_with_second_sub(
                            ui,
                            &script,
                            st,
                            None,
                            Some(&second_doc),
                            &pal,
                            &cat,
                        );
                    });
                },
            );
            out.textures_delta.clear();
            out
        };
        let _ = run_sec_frame(&mut state);
        let out = run_sec_frame(&mut state);

        let mut matched_fg = None;
        let mut stack: Vec<&Shape> = out.shapes.iter().map(|cs| &cs.shape).collect();
        while let Some(shape) = stack.pop() {
            match shape {
                Shape::Text(t) if t.galley.text() == "Matched Sec" => {
                    matched_fg = Some(t.override_text_color.unwrap_or(t.fallback_color));
                }
                Shape::Vec(v) => stack.extend(v.iter()),
                _ => {}
            }
        }
        let fg = matched_fg.expect("Matched Sec rendered");
        let c = theme::contrast(
            pal.grid_active_bg,
            theme::Rgba8::rgb(fg.r(), fg.g(), fg.b()),
        );
        assert!(
            c >= 4.5,
            "Rendered Second-sub text on active row failed 4.5:1 on {spec:?}: {c:.2}"
        );
    }
}

#[test]
fn offscreen_batch_sync_row_caps_dirty_rows_and_skips_eager_hydration() {
    let script = sample_script(20_000);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);

    let mut scratch = Vec::new();
    let ev = script.events().nth(100).expect("row 100").clone();
    let mut modified = ev.clone();
    modified.set_text("Edited batch line".to_owned());

    let start = std::time::Instant::now();
    for row_idx in 64..20_000 {
        #[allow(clippy::cast_possible_truncation)]
        let cs = (row_idx as u32) * 100;
        modified.set_start(AssTime::from_cs(cs));
        modified.set_end(AssTime::from_cs(cs + 120));
        state.sync_row(row_idx, &modified);
    }
    let elapsed = start.elapsed();
    assert!(
        elapsed.as_millis() < 200,
        "20k off-screen sync_row took {elapsed:?} (O(N^2) regression)"
    );
    assert!(
        state.spell.take_all_dirty(),
        "exceeding 128 dirty rows must promote to all_dirty"
    );
    state.spell.take_dirty_rows(&mut scratch);
    assert!(
        scratch.is_empty(),
        "dirty_rows must be cleared when promoted to all_dirty"
    );
    assert!(
        state.row_display_text(10_000).is_none(),
        "off-screen rows must remain unhydrated after sync_row"
    );
}

#[test]
fn line_filter_rebuilds_lazily_after_adding_karaoke_tag_under_all() {
    let mut script = sample_script(3);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert_eq!(state.model.line_filter(), LineFilter::All);

    script
        .ensure_events_section_mut()
        .get_event_mut(1)
        .expect("row 1")
        .set_text(r"{\k50}ka{\k50}ra".to_owned());
    state.sync_text_from_script(&script);

    // Even switching via `state.model.set_line_filter` (like `ui-shell`) or `state.set_line_filter`
    // must surface row 1 in Karaoke filter once synced or rendered.
    state.set_line_filter(LineFilter::Karaoke, &script);
    assert_eq!(state.model.visible_row_count(), 1);
    assert_eq!(state.model.logical_row_at_visible(0), Some(1));
}

#[test]
fn scroll_at_bottom_of_200k_rows_does_not_freeze_on_25px_wheel_delta() {
    let mut script = ScriptFile::new_default();
    {
        let sec = script.ensure_events_section_mut();
        for i in 0..200_000 {
            sec.push_event(AssEvent::dialogue(
                AssTime::from_cs(i * 10),
                AssTime::from_cs(i * 10 + 10),
                "Line",
            ));
        }
    }
    let mut state = SubtitleGridState::default();
    let _ = state.sync_from_script_first_screen(&script);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 500.0));

    // Near bottom of 200k rows (~4.1M px scroll_y).
    state.model.scroll_y = 4_100_000.0;
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let settled = state.model.scroll_y;
    assert!(settled > 4_000_000.0);

    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(Pos2::new(200.0, 200.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(0.0, -25.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert!(
        (state.model.scroll_y - settled).abs() > 1.0,
        "25px wheel delta at scroll_y={settled} must move instead of freezing in jitter tolerance"
    );
}

#[test]
fn grid_spell_visible_rows_skips_collapsed_fold_gaps() {
    let script = sample_script(200);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.set_folds(vec![grid_model::FoldRange {
        id: 0,
        start: 1,
        end: 198,
        collapsed: true,
    }]);
    assert_eq!(state.model.fold_header_at(1), Some((true, 198)));

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    assert_eq!(state.spell.visible_rows, vec![0, 1, 199]);
}

#[test]
fn sync_row_updates_comment_rows_delta_and_invalidates_spell_on_tag_or_meta_change() {
    let script = sample_script(2);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(!state.has_any_comment());

    state.spell.set_row(
        0,
        &[SpellSpan {
            range: 0..4,
            soft: false,
        }],
    );
    assert_eq!(state.spell.row_spans(0).len(), 1);

    // Inserting {\k10} preserves Simplify display_text, yet shifts marker_offsets -> must clear spell.
    let mut ev0 = script.events().next().expect("ev0").clone();
    ev0.set_text(format!("{{\\k10}}{}", ev0.text()));
    state.sync_row(0, &ev0);
    assert!(
        state.spell.row_spans(0).is_empty(),
        "override tag edit must invalidate cached spell spans"
    );

    // Toggling Comment via sync_row updates comment_rows delta and invalidates spell.
    state.spell.set_row(
        0,
        &[SpellSpan {
            range: 0..4,
            soft: false,
        }],
    );
    ev0.set_kind(EventKind::Comment);
    state.sync_row(0, &ev0);
    assert!(state.has_any_comment());
    assert_eq!(state.spell.row_spans(0), []);

    ev0.set_kind(EventKind::Dialogue);
    state.sync_row(0, &ev0);
    assert!(!state.has_any_comment());
}

#[test]
fn auto_fit_column_width_uses_total_rows_and_display_text_with_single_font_lock() {
    let mut script = sample_script(5);
    script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("ev0")
        .set_text(format!("{{\\p1}}m 0 0 l {}", "100 100 ".repeat(200)));
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 400.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let font_body = FontId::proportional(12.0);
    let num_w = super::render::auto_fit_column_width(
        &ctx,
        &font_body,
        &cat,
        &script,
        &state,
        GridColumn::LineNumber,
    );
    let text_w = super::render::auto_fit_column_width(
        &ctx,
        &font_body,
        &cat,
        &script,
        &state,
        GridColumn::Text,
    );
    assert!(
        num_w >= 18.0 && text_w < 1200.0,
        "capped display_text fit={text_w}, num_w={num_w}"
    );
    let _ = (pal, screen);
}

#[test]
fn w14_6b_ui_70_sync_times_from_script_refreshes_line_class_under_active_filter() {
    let mut script = ScriptFile::new_default();
    let ev0 = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(0),
        ass_core::AssTime::from_cs(100),
        "First",
    );
    let ev1 = ass_core::AssEvent::dialogue(
        ass_core::AssTime::from_cs(200),
        ass_core::AssTime::from_cs(300),
        "{\\k20}Ka{\\k20}ra",
    );
    {
        let sec = script.ensure_events_section_mut();
        sec.push_event(ev0);
        sec.push_event(ev1);
    }

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.set_line_filter(LineFilter::Dialogue, &script);
    assert_eq!(state.model.line_class_of(0), Some(LineClass::Dialogue));

    // Mark line class dirty (e.g. deferred class rebuild) and call sync_times_from_script while filtered.
    state.model.mark_line_class_dirty();
    {
        let ev = script
            .ensure_events_section_mut()
            .get_event_mut(0)
            .expect("ev0");
        ev.set_end(ass_core::AssTime::from_cs(150));
    }
    state.sync_times_from_script(&script);
    assert!(
        !state.model.is_line_class_dirty(),
        "sync_times_from_script must clear dirty LineClassIndex immediately when LineFilter != All"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w16_grid_auto_columns_actor_default_and_effect_margins() {
    let vis = grid_model::ColumnVisibility::default();
    assert!(vis.actor);
    assert!(vis.effect && vis.margin_l && vis.margin_r && vis.margin_v);

    let mut script = sample_script(2);
    let mut state = SubtitleGridState::default();
    assert_eq!(state.cps_warn_threshold, 16);
    assert_eq!(state.cps_error_threshold, 25);
    assert!(state.highlight_visible_subtitles);
    assert!(state.smart_timing_enabled);
    assert!(!state.col_visibility_changed_by_user);

    state.sync_from_script(&script);
    assert!(!state.is_column_shown(GridColumn::Actor));
    assert!(!state.is_column_shown(GridColumn::Effect));
    assert!(!state.is_column_shown(GridColumn::MarginL));
    assert!(!state.is_column_shown(GridColumn::MarginR));
    assert!(!state.is_column_shown(GridColumn::MarginV));

    let ev0 = script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("ev0");
    ev0.set_name("Host".to_owned());
    ev0.set_effect("scroll".to_owned());
    ev0.set_margin_r(12);
    ev0.set_margin_v(8);
    let ev0_clone = ev0.clone();
    state.sync_row(0, &ev0_clone);
    assert!(state.is_column_shown(GridColumn::Actor));
    assert!(state.is_column_shown(GridColumn::Effect));
    assert!(state.is_column_shown(GridColumn::MarginR));
    assert!(state.is_column_shown(GridColumn::MarginV));
    assert!(!state.is_column_shown(GridColumn::MarginL));

    // User toggling header context menu column sets `col_visibility_changed_by_user`.
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 320.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let hdr_pos = Pos2::new(80.0, 8.0 + state.row_height * 0.5);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(hdr_pos),
            egui::Event::PointerButton {
                pos: hdr_pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: hdr_pos,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let (out_menu, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let menu_top = 8.0 + state.row_height;
    let find_text_rect = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Rect> {
        fn walk(shape: &Shape, label: &str, min_y: f32) -> Option<Rect> {
            match shape {
                Shape::Text(ts) if ts.galley.job.text == label && ts.pos.y > min_y => {
                    Some(Rect::from_min_size(ts.pos, ts.galley.size()))
                }
                Shape::Vec(v) => v.iter().find_map(|s| walk(s, label, min_y)),
                _ => None,
            }
        }
        shapes
            .iter()
            .find_map(|cs| walk(&cs.shape, label, menu_top))
    };
    let actor_cb = find_text_rect(&out_menu.shapes, "Actor")
        .expect("Actor checkbox in header context menu")
        .center();
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(actor_cb),
            egui::Event::PointerButton {
                pos: actor_cb,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: actor_cb,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert!(
        state.col_visibility_changed_by_user,
        "header context menu toggle must set col_visibility_changed_by_user"
    );
    assert!(!state.model.columns.actor);
}

#[test]
#[allow(clippy::too_many_lines)]
fn w16_grid_start_end_centered() {
    fn walk_text_rects(shape: &Shape, out: &mut Vec<(String, Rect)>) {
        match shape {
            Shape::Text(ts) => {
                out.push((
                    ts.galley.job.text.clone(),
                    Rect::from_min_size(ts.pos, ts.galley.size()),
                ));
            }
            Shape::Vec(v) => {
                for s in v {
                    walk_text_rects(s, out);
                }
            }
            _ => {}
        }
    }
    let mut script = sample_script(2);
    script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("ev0")
        .set_start(AssTime::from_cs(123));
    script
        .ensure_events_section_mut()
        .get_event_mut(0)
        .expect("ev0")
        .set_end(AssTime::from_cs(456));
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1000.0, 300.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let ln_w = state.column_widths[SubtitleGridState::column_index(GridColumn::LineNumber)];
    let start_w = state.column_widths[SubtitleGridState::column_index(GridColumn::Start)];
    let end_w = state.column_widths[SubtitleGridState::column_index(GridColumn::End)];
    let start_left = 8.0 + ln_w;
    let start_center_x = start_left + start_w * 0.5;
    let end_left = start_left + start_w;
    let end_center_x = end_left + end_w * 0.5;

    let mut text_rects = Vec::new();
    for cs in &out.shapes {
        walk_text_rects(&cs.shape, &mut text_rects);
    }
    let start_hdr = text_rects
        .iter()
        .find(|(t, _)| t == "Start")
        .expect("Start header");
    let start_hdr_cx = start_hdr.1.center().x;
    assert!(
        (start_hdr_cx - start_center_x).abs() < 2.0,
        "Start header center {start_hdr_cx} must match column center {start_center_x}"
    );
    let end_hdr = text_rects
        .iter()
        .find(|(t, _)| t == "End")
        .expect("End header");
    let end_hdr_cx = end_hdr.1.center().x;
    assert!(
        (end_hdr_cx - end_center_x).abs() < 2.0,
        "End header center {end_hdr_cx} must match column center {end_center_x}"
    );

    // Verify grid uses hlouis_grid custom font family when loaded.
    let galleys = ui_theme::galley_check::text_galleys(&out.shapes);
    let start_hdr_gal = galleys
        .iter()
        .find(|g| g.job.text == "Start")
        .expect("Start header galley");
    assert!(
        start_hdr_gal.job.sections.iter().all(|s| matches!(
            &s.format.font_id.family,
            egui::FontFamily::Name(n) if n.as_ref() == ui_theme::GRID_FONT_FAMILY_NAME
        )),
        "grid galleys must use custom GRID_FONT_FAMILY_NAME"
    );

    // Check row 0 Start time cell glyphs span symmetrically around start_center_x (H-centered).
    let header_bot = 8.0 + state.row_height;
    let row0_start_glyphs: Vec<(f32, f32)> = text_rects
        .iter()
        .filter(|(_, r)| {
            r.top() >= header_bot
                && r.top() < header_bot + state.row_height
                && r.left() >= start_left
                && r.left() < end_left
        })
        .map(|(_, r)| (r.left(), r.right()))
        .collect();
    let min_x = row0_start_glyphs
        .iter()
        .map(|p| p.0)
        .fold(f32::INFINITY, f32::min);
    let max_x = row0_start_glyphs
        .iter()
        .map(|p| p.1)
        .fold(f32::NEG_INFINITY, f32::max);
    let cell_cx = f32::midpoint(min_x, max_x);
    assert!(
        (cell_cx - start_center_x).abs() < 2.5,
        "Start cell center {cell_cx} must match column center {start_center_x}"
    );
}

#[test]
fn w16_grid_smart_insert_context_menu_action() {
    let script = sample_script(3);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 320.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let row0_pos = Pos2::new(200.0, 8.0 + state.row_height * 1.5);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(row0_pos),
            egui::Event::PointerButton {
                pos: row0_pos,
                button: egui::PointerButton::Secondary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: row0_pos,
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let (out_menu, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let smart_lbl = cat
        .get("grid-ctx-insert-smart")
        .unwrap_or("Insert (smart-timing)");
    let find_menu_btn = |shapes: &[egui::epaint::ClippedShape], label: &str| -> Option<Pos2> {
        fn walk(shape: &Shape, label: &str) -> Option<Pos2> {
            match shape {
                Shape::Text(ts) if ts.galley.job.text == label => {
                    Some(ts.pos + ts.galley.size() * 0.5)
                }
                Shape::Vec(v) => v.iter().find_map(|s| walk(s, label)),
                _ => None,
            }
        }
        shapes.iter().find_map(|cs| walk(&cs.shape, label))
    };
    let smart_btn = find_menu_btn(&out_menu.shapes, smart_lbl)
        .expect("Insert (smart-timing) item must render in row context menu");

    let (_, act) = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(smart_btn),
            egui::Event::PointerButton {
                pos: smart_btn,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: smart_btn,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    assert_eq!(act, Some(GridAction::InsertAfterSmart));
}

fn flatten_grid_texts(shape: &Shape, out: &mut Vec<(Pos2, Vec2, String)>) {
    match shape {
        Shape::Text(t) => out.push((t.pos, t.galley.size(), t.galley.job.text.clone())),
        Shape::Vec(v) => {
            for s in v {
                flatten_grid_texts(s, out);
            }
        }
        _ => {}
    }
}

#[test]
fn w16_margin_columns_default_42px_and_center_align_values() {
    let idx_left = SubtitleGridState::column_index(GridColumn::MarginL);
    let idx_right = SubtitleGridState::column_index(GridColumn::MarginR);
    let idx_vert = SubtitleGridState::column_index(GridColumn::MarginV);

    let raw = "[Script Info]\nScriptType: v4.00+\n\n\
               [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
               Dialogue: 0,0:00:01.00,0:00:02.00,Default,,5,42,1234,,Margins check\n";
    let script = ass_core::parse_ass(raw).value;
    let mut state = SubtitleGridState::default();
    assert!((state.column_widths[idx_left] - 42.0).abs() < f32::EPSILON);
    assert!((state.column_widths[idx_right] - 42.0).abs() < f32::EPSILON);
    assert!((state.column_widths[idx_vert] - 42.0).abs() < f32::EPSILON);

    state.sync_from_script(&script);
    state.model.columns.margin_l = true;
    state.model.columns.margin_r = true;
    state.model.columns.margin_v = true;

    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1024.0, 260.0));
    let mut left_offset = 0.0_f32;
    let mut out = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        },
        |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                left_offset = ui.available_rect_before_wrap().left();
                let _ = show_subtitle_grid(ui, &script, &mut state, None, &pal, &cat);
            });
        },
    );
    out.textures_delta.clear();

    // Compute exact column horizontal spans for MarginL, MarginR, MarginV.
    let mut col_x = left_offset;
    let mut margin_spans = [(GridColumn::MarginL, 0.0_f32, 0.0_f32); 3];
    let mut found = 0usize;
    for &col in &state.column_order {
        if col == GridColumn::Second || !state.is_column_shown(col) {
            continue;
        }
        let w = state.column_widths[SubtitleGridState::column_index(col)];
        if matches!(
            col,
            GridColumn::MarginL | GridColumn::MarginR | GridColumn::MarginV
        ) {
            margin_spans[found] = (col, col_x, col_x + w);
            found += 1;
        }
        col_x += w;
    }
    assert_eq!(found, 3);

    let mut texts = Vec::new();
    for cs in &out.shapes {
        flatten_grid_texts(&cs.shape, &mut texts);
    }

    // Body starts below header row (`header_h == state.row_height`).
    let body_y_min = state.row_height;
    let body_texts: Vec<_> = texts.iter().filter(|(p, _, _)| p.y >= body_y_min).collect();
    for &(_col, x0, x1) in &margin_spans {
        let col_mid = f32::midpoint(x0, x1);
        let in_col: Vec<_> = body_texts
            .iter()
            .filter(|(p, _, _)| p.x >= x0 && p.x < x1)
            .collect();
        assert!(
            !in_col.is_empty(),
            "expected margin glyph shapes inside [{x0}..{x1}]"
        );
        let min_x = in_col
            .iter()
            .map(|(p, _, _)| p.x)
            .fold(f32::INFINITY, f32::min);
        let max_x = in_col
            .iter()
            .map(|(p, sz, _)| p.x + sz.x)
            .fold(f32::NEG_INFINITY, f32::max);
        let glyph_mid = f32::midpoint(min_x, max_x);
        assert!(
            (glyph_mid - col_mid).abs() <= 2.5,
            "margin text in [{x0}..{x1}] not centered: glyph_mid={glyph_mid} col_mid={col_mid}"
        );
        assert!(min_x >= x0 + 1.0 && max_x <= x1 - 1.0);
    }
}

#[test]
fn w17_06_row_dividers_painted_after_all_row_fills_and_no_trailing_col_divider() {
    let script = sample_script(4);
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
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 220.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut max_row_fill_idx = 0usize;
    let mut min_body_h_div_idx = usize::MAX;
    let body_top = 8.0 + state.row_height;
    let mut has_trailing_right_v_div = false;
    let mut col_div_color = None;

    for (i, cs) in out.shapes.iter().enumerate() {
        match &cs.shape {
            egui::Shape::Rect(r)
                if r.fill != Color32::TRANSPARENT
                    && r.rect.top() >= body_top - 1.0
                    && r.rect.width() > 400.0 =>
            {
                max_row_fill_idx = max_row_fill_idx.max(i);
            }
            egui::Shape::LineSegment { points, stroke } => {
                let horizontal = (points[0].y - points[1].y).abs() < 0.05
                    && (points[1].x - points[0].x).abs() > 400.0;
                if horizontal && points[0].y > body_top + 1.0 {
                    min_body_h_div_idx = min_body_h_div_idx.min(i);
                }
                let vertical = (points[0].x - points[1].x).abs() < 0.05
                    && (points[1].y - points[0].y).abs() > 5.0;
                if vertical {
                    col_div_color.get_or_insert(stroke.color);
                    if (points[0].x - (8.0 + (900.0 - 16.0))).abs() < 1.5 {
                        has_trailing_right_v_div = true;
                    }
                }
            }
            _ => {}
        }
    }
    assert!(
        min_body_h_div_idx > max_row_fill_idx && min_body_h_div_idx != usize::MAX,
        "all body horizontal dividers ({min_body_h_div_idx}) must be emitted AFTER all row fills ({max_row_fill_idx})"
    );
    assert!(
        !has_trailing_right_v_div,
        "outer-right trailing vertical divider must not be drawn"
    );
    let col_stroke = col_div_color.expect("vertical divider painted");
    let col_rgba = theme::Rgba8::rgb(col_stroke.r(), col_stroke.g(), col_stroke.b());
    assert!(
        theme::contrast(col_rgba, pal.grid_bg) > theme::contrast(pal.border, pal.grid_bg),
        "W17-07 vertical column divider contrast must exceed base palette.border contrast"
    );
}

#[test]
fn w17_13_selected_comment_row_uses_distinct_fill() {
    for (spec, classic) in [
        (ThemeSpec::Light, true),
        (ThemeSpec::Light, false),
        (ThemeSpec::Dark, false),
        (ThemeSpec::AquaSplash, false),
    ] {
        let mut script = sample_script(2);
        let mut state = SubtitleGridState {
            classic_light_colors: classic,
            ..Default::default()
        };
        state.sync_from_script(&script);
        let pal = theme::palette(spec);
        let cat = Catalog::for_locale(Locale::En);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 200.0));
        let (out_dial, _) =
            run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let ev0 = script
            .ensure_events_section_mut()
            .get_event_mut(0)
            .expect("ev0");
        ev0.set_kind(EventKind::Comment);
        let ev0_c = ev0.clone();
        state.sync_row(0, &ev0_c);
        let (out_comm, _) =
            run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

        let expected_dial_fill = if classic {
            Color32::from_rgb(206, 255, 231)
        } else {
            rgba(pal.grid_active_bg)
        };
        let expected_comm_fill = if classic {
            Color32::from_rgb(211, 238, 238)
        } else {
            rgba(pal.grid_selected_comment_bg)
        };
        #[allow(clippy::items_after_statements)]
        fn collect_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<egui::epaint::RectShape> {
            fn walk(shape: &egui::epaint::Shape, out: &mut Vec<egui::epaint::RectShape>) {
                match shape {
                    egui::epaint::Shape::Rect(r) => out.push(r.clone()),
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            walk(s, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for cs in shapes {
                walk(&cs.shape, &mut out);
            }
            out
        }
        assert_ne!(expected_dial_fill, expected_comm_fill);
        assert!(
            collect_rects(&out_dial.shapes)
                .iter()
                .any(|r| r.fill == expected_dial_fill),
            "{spec:?}/classic={classic}: missing dialogue selected fill"
        );
        assert!(
            collect_rects(&out_comm.shapes)
                .iter()
                .any(|r| r.fill == expected_comm_fill),
            "{spec:?}/classic={classic}: missing selected-comment fill"
        );
    }
}

#[test]
fn h01_03_grid_font_size_scales_default_row_height_and_preserves_custom_override() {
    let script = sample_script(3);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::FontConfig {
        grid_size: 18.0,
        ..ui_theme::FontConfig::default()
    };
    let style = ui_theme::build_style(&pal, false, &fonts);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(&fonts));
    ctx.set_global_style(style);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 260.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    assert!(
        (state.row_height - 20.85 * 1.5).abs() < 0.05,
        "expected row_height to scale with grid_font_size=18: got {}",
        state.row_height
    );

    let mut custom_state = SubtitleGridState {
        row_height: 24.0,
        ..Default::default()
    };
    custom_state.sync_from_script(&script);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut custom_state,
        None,
        &pal,
        &cat,
    );
    assert!(
        (custom_state.row_height - 24.0).abs() < 1e-4,
        "explicit row_height must not be clobbered"
    );
}

#[test]
fn opus_9_and_h07_03_cps_honors_options_and_unclosed_braces() {
    assert_eq!(
        compute_text_cps_with_options(r"a\hb!", 0, 100, true, true),
        2
    );
    assert_eq!(
        compute_text_cps_with_options(r"a\hb!", 0, 100, false, false),
        4
    );
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "{unclosed hello",
        ),
    );
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert_eq!(state.cached_row(0).map(|r| r.cps), Some(6));
    assert_eq!(state.cached_row(0).map(|r| r.cps_exempt), Some(false));

    let mut prefs = InterfacePrefs {
        hide_overrides_mode: 0,
        ignore_whitespace: false,
        ignore_punctuation: false,
        ..InterfacePrefs::default()
    };
    state.apply_interface_prefs(&prefs, &script);
    assert!(
        state.cached_row(0).is_none(),
        "prefs toggle must invalidate hydrated cache"
    );
    assert_eq!(
        compute_text_cps_with_options("{unclosed hello", 0, 200, false, false),
        7
    );
    prefs.hide_overrides_mode = 2;
    state.apply_interface_prefs(&prefs, &script);
}

#[test]
fn h07_01_over_256_visible_rows_do_not_collide_or_paint_stale_galleys() {
    fn collect_texts(shape: &egui::Shape, out: &mut Vec<String>) {
        match shape {
            egui::Shape::Text(ts) => out.push(ts.galley.text().to_owned()),
            egui::Shape::Vec(v) => {
                for s in v {
                    collect_texts(s, out);
                }
            }
            _ => {}
        }
    }

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..270u32 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!("UniqueLine_{i}"),
            ),
        );
    }
    let mut state = SubtitleGridState {
        row_height: 20.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 6000.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut painted = Vec::new();
    for cs in &out.shapes {
        collect_texts(&cs.shape, &mut painted);
    }
    assert!(
        painted.iter().any(|t| t == "UniqueLine_0"),
        "row 0 galley must not be overwritten by row 256"
    );
    assert!(
        painted.iter().any(|t| t == "UniqueLine_256"),
        "row 256 galley must also paint cleanly"
    );
}

#[test]
fn h07_04_drag_select_selects_multi_row_range() {
    let script = sample_script(8);
    let mut state = SubtitleGridState {
        row_height: 20.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 260.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let p_row1 = Pos2::new(200.0, 8.0 + 20.0 + 20.0 * 1.5);
    let p_row4 = Pos2::new(200.0, 8.0 + 20.0 + 20.0 * 4.5);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(p_row1),
            egui::Event::PointerButton {
                pos: p_row1,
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
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerMoved(p_row4)],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerButton {
            pos: p_row4,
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
    assert_eq!(state.model.selected_indices(), vec![1, 2, 3, 4]);
    assert_eq!(state.model.active_row(), Some(4));
}

#[test]
fn h07_05_and_h07_12_manual_col_visibility_and_delta_quick_filter() {
    let mut script = sample_script(4);
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    assert!(!state.is_column_shown(GridColumn::Layer));
    state.set_user_col_override(GridColumn::Layer, true);
    assert!(
        state.is_column_shown(GridColumn::Layer),
        "user-enabled Layer column must remain visible even when all layers are 0"
    );

    let prev_lc_len = state.model.line_class_index().len();
    state.filter.text = "match_me".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(state.model.visible_row_count(), 0);

    let ev1 = script
        .ensure_events_section_mut()
        .get_event_mut(1)
        .expect("ev1");
    ev1.set_text("hello match_me world".to_owned());
    let ev1_c = ev1.clone();
    state.sync_row(1, &ev1_c);
    assert!(state.update_quick_filter_row(&script, 1, None));
    assert_eq!(state.model.visible_row_count(), 1);
    assert_eq!(state.model.logical_row_at_visible(0), Some(1));
    assert_eq!(state.model.line_class_index().len(), prev_lc_len);
}

#[test]
fn h07_06_trailing_marker_overflow_moves_row_into_clipped_text_batch() {
    let plain = "Hello trailing tag marker overflow width";
    let mut script = ScriptFile::new_default();
    script.ensure_events_section_mut().insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            format!(r"{plain}{{\b0}}{{\i0}}"),
        ),
    );
    let mut state = SubtitleGridState::default();
    state.display_cfg.mode = TagDisplayMode::Simplify;
    state.tag_marker = HiddenTagMarker::AegisubCircle;
    state.sync_from_script(&script);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut warm = ctx.run_ui(
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(420.0, 160.0))),
            ..Default::default()
        },
        |_| {},
    );
    warm.textures_delta.clear();
    let mut vis = [(GridColumn::LineNumber, 0usize, 0.0_f32, 0.0_f32); 13];
    let n = crate::render::compute_vis_cols_for_test(&state, 420.0, false, &mut vis);
    let text_col_entry = vis[..n]
        .iter()
        .find(|c| c.0 == GridColumn::Text)
        .expect("Text visible");
    let text_x0 = 8.0 + text_col_entry.2;
    let g_plain = ctx.fonts_mut(|f| {
        f.layout_no_wrap(plain.to_owned(), FontId::proportional(12.0), Color32::WHITE)
    });
    // Make Text column width > 120 px (above compute_vis_cols min) and equal to
    // `CELL_LEFT_PAD + g_plain.size().x + 2.0` so `plain` fits alone while trailing markers overflow.
    let target_col_w = (CELL_LEFT_PAD + g_plain.size().x + 2.0).max(124.0);
    assert!(
        CELL_LEFT_PAD + g_plain.size().x > 120.0,
        "test string must exceed compute_vis_cols 120px minimum"
    );
    let screen_w = text_x0 + target_col_w + 8.0;
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(screen_w, 160.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let expected_right = text_x0 + target_col_w;
    let mut has_clipped_plain = false;
    for cs in &out.shapes {
        if (cs.clip_rect.max.x - expected_right).abs() < 1.5
            && let egui::Shape::Text(ts) = &cs.shape
            && ts.galley.text() == plain
        {
            has_clipped_plain = true;
        }
    }
    assert!(
        has_clipped_plain,
        "row with trailing tag marker extending past Text col_w must use text_clip"
    );
}

#[test]
fn w17b_04_colliding_unselected_rows_render_red_text_and_cream_bg_even_without_video() {
    let ass = "\
[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:03.71,0:00:07.30,Default,,0,0,0,,SelectedLine
Dialogue: 0,0:00:07.20,0:00:08.30,Default,,0,0,0,,CollidingLine
Comment: 0,0:00:05.00,0:00:06.00,Default,,0,0,0,,CommentOverlap
Dialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,DisjointLine
";
    let script = ass_core::parse_ass(ass).value;

    let mut state = SubtitleGridState {
        classic_light_colors: true,
        line_num_bg_override: Some(Color32::from_rgb(196, 236, 201)),
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.set_selection(Some(0), &[0]);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 260.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut found_cream_bg = false;
    let mut selected_text_col = None;
    let mut colliding_text_col = None;
    let mut colliding_num_col = None;
    let mut comment_text_col = None;
    let mut disjoint_text_col = None;

    for cs in &out.shapes {
        match &cs.shape {
            egui::Shape::Rect(r)
                if r.fill == Color32::from_rgb(255, 253, 234) && r.rect.width() > 300.0 =>
            {
                found_cream_bg = true;
            }
            egui::Shape::Text(ts) => {
                let txt = ts.galley.text();
                let col = ts.override_text_color.unwrap_or(ts.fallback_color);
                if txt == "SelectedLine" {
                    selected_text_col = Some(col);
                } else if txt == "CollidingLine" {
                    colliding_text_col = Some(col);
                } else if txt == "2" {
                    colliding_num_col = Some(col);
                } else if txt == "CommentOverlap" {
                    comment_text_col = Some(col);
                } else if txt == "DisjointLine" {
                    disjoint_text_col = Some(col);
                }
            }
            _ => {}
        }
    }

    assert!(
        found_cream_bg,
        "W17b-04: colliding row must paint Aegisub cream #FFFDEA bg even with video_time_cs=None"
    );
    assert_eq!(
        selected_text_col,
        Some(Color32::from_rgb(16, 16, 16)),
        "W17b-04: selected row must keep normal dark text color"
    );
    let red = colliding_text_col.expect("CollidingLine text painted");
    assert!(
        red.r() >= 220 && red.g() <= 30 && red.b() <= 30,
        "W17b-04: colliding unselected row must turn red, got {red:?}"
    );
    if let Some(num_red) = colliding_num_col {
        assert!(
            num_red.r() >= 190 && num_red.g() <= 30 && num_red.b() <= 30,
            "W17b-04: colliding row `#` line number must also turn red over line_num_bg_override, got {num_red:?}"
        );
    }
    let comm_col = comment_text_col.expect("CommentOverlap painted");
    assert!(
        comm_col.r() < 150,
        "W17b-04: overlapping comment row must not turn collision red, got {comm_col:?}"
    );
    assert_eq!(disjoint_text_col, Some(Color32::from_rgb(16, 16, 16)));
}

#[test]
fn opus_59_strips_fold_extradata_prefix_in_all_tag_modes() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(100), "{=42}PlainFold"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(200),
            r"{=1=23}{\b1}StyledFold",
        ),
    );
    sec.insert_event(
        2,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(300), "{=99}"),
    );

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 260.0));

    for mode in [
        TagDisplayMode::Show,
        TagDisplayMode::Simplify,
        TagDisplayMode::Hide,
    ] {
        let mut state = SubtitleGridState::default();
        state.display_cfg.mode = mode;
        state.tag_marker = HiddenTagMarker::AegisubCircle;
        state.sync_from_script(&script);

        assert_eq!(
            state.cached_row(0).map(|r| r.display_text.as_str()),
            Some("PlainFold")
        );
        assert!(
            state
                .cached_row(0)
                .is_some_and(|r| r.marker_offsets.is_empty()),
            "{mode:?}: fold extradata prefix must not leave phantom tag marker"
        );
        assert_eq!(
            state.cached_row(2).map(|r| r.display_text.as_str()),
            Some("")
        );
        assert!(
            state
                .cached_row(2)
                .is_some_and(|r| r.marker_offsets.is_empty())
        );

        let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
        let mut texts = Vec::new();
        for cs in &out.shapes {
            flatten_grid_texts(&cs.shape, &mut texts);
        }
        assert!(
            !texts.iter().any(|(_, _, t)| t.contains("{=42}")
                || t.contains("{=1=23}")
                || t.contains("{=99}")),
            "{mode:?}: grid Text column must never leak fold extradata prefix, got {texts:?}"
        );
        assert!(
            texts.iter().any(|(_, _, t)| t == "PlainFold"),
            "{mode:?}: PlainFold must remain visible"
        );
        if mode == TagDisplayMode::Show {
            assert!(
                texts.iter().any(|(_, _, t)| t == r"{\b1}StyledFold"),
                "Show mode must keep ASS tags while stripping {{=1=23}}, got {texts:?}"
            );
        } else {
            assert!(
                texts.iter().any(|(_, _, t)| t == "StyledFold"),
                "{mode:?}: StyledFold must render cleanly"
            );
        }
    }
}

#[derive(Default)]
struct FoldShapeProbe {
    found_collapsed_row: bool,
    found_left_accent_bar: bool,
    badge_pill_rect: Option<Rect>,
    glyph_pieces: Vec<(f32, Pos2, String)>,
    fold_frame_segments: usize,
    fold_gutter_rails: usize,
}

fn collect_fold_shapes(
    shape: &Shape,
    collapsed_bg: Color32,
    fold_border: Color32,
    probe: &mut FoldShapeProbe,
) {
    match shape {
        Shape::Rect(r) => {
            if r.fill == collapsed_bg && r.rect.width() > 300.0 {
                probe.found_collapsed_row = true;
            }
            if r.fill == fold_border
                && (r.rect.width() - 3.0).abs() < 0.6
                && r.rect.height() >= 20.0
            {
                probe.found_left_accent_bar = true;
            }
            if r.fill != Color32::TRANSPARENT
                && r.stroke.color == fold_border
                && (18.0..=60.0).contains(&r.rect.width())
                && r.rect.height() <= 20.0
            {
                probe.badge_pill_rect = Some(r.rect);
            }
        }
        Shape::LineSegment { points, stroke }
            if (stroke.width - 1.5).abs() < 0.05 && stroke.color == fold_border =>
        {
            let dx = (points[1].x - points[0].x).abs();
            let dy = (points[1].y - points[0].y).abs();
            if dy <= 0.1 && dx > 400.0 {
                probe.fold_frame_segments += 1;
            } else if dx <= 0.1 && dy >= 16.0 {
                if points[0].x > 700.0 || points[0].x <= 13.0 {
                    probe.fold_frame_segments += 1;
                } else if points[0].x > 13.0 && points[0].x <= 40.0 {
                    probe.fold_gutter_rails += 1;
                }
            } else if dy <= 0.1 && (3.0..=8.0).contains(&dx) {
                probe.fold_gutter_rails += 1;
            }
        }
        Shape::Text(ts) => {
            probe.glyph_pieces.push((
                ts.pos.x,
                Rect::from_min_size(ts.pos, ts.galley.size()).center(),
                ts.galley.text().to_owned(),
            ));
        }
        Shape::Vec(v) => {
            for s in v {
                collect_fold_shapes(s, collapsed_bg, fold_border, probe);
            }
        }
        _ => {}
    }
}

#[test]
fn w18_ui_17_folding_collapsed_and_expanded_visuals() {
    let script = sample_script(10);
    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.set_folds(vec![
        grid_model::FoldRange {
            id: 1,
            start: 1,
            end: 3,
            collapsed: true,
        },
        grid_model::FoldRange {
            id: 2,
            start: 5,
            end: 8,
            collapsed: false,
        },
        grid_model::FoldRange {
            id: 3,
            start: 6,
            end: 7,
            collapsed: false,
        },
    ]);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(800.0, 320.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let collapsed_bg = rgba(pal.grid_fold_collapsed_bg);
    let fold_border = rgba(pal.grid_fold_frame_border);
    let mut probe = FoldShapeProbe::default();
    for cs in &out.shapes {
        collect_fold_shapes(&cs.shape, collapsed_bg, fold_border, &mut probe);
    }

    assert!(probe.found_collapsed_row, "collapsed fold row fill missing");
    assert!(
        probe.found_left_accent_bar,
        "collapsed fold 3px left accent bar missing"
    );
    let pill_r = probe
        .badge_pill_rect
        .expect("collapsed fold [+N] pill background missing");
    let mut badge_chars: Vec<(f32, String)> = probe
        .glyph_pieces
        .iter()
        .filter(|(_, center, _)| pill_r.contains(*center))
        .map(|(x, _, s)| (*x, s.clone()))
        .collect();
    badge_chars.sort_by(|a, b| a.0.total_cmp(&b.0));
    let badge_str: String = badge_chars.into_iter().map(|(_, s)| s).collect();
    assert_eq!(badge_str, "[+2]", "collapsed fold badge must spell [+2]");
    assert!(
        probe.fold_frame_segments >= 8,
        "expanded outer + nested folds must paint 1.5px bounding frames (got {})",
        probe.fold_frame_segments
    );
    assert!(
        probe.fold_gutter_rails >= 4,
        "expanded outer + nested folds must paint # gutter rails and end hooks (got {})",
        probe.fold_gutter_rails
    );

    // Verify partial scroll clipping: scroll partway down expanded outer fold 5..=8 so top cap at row 5 scrolls offscreen,
    // bottom cap at row 8 remains visible, and frame still renders cleanly.
    state.model.scroll_y = 22.0 * 4.0;
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let (out_scrolled, _) =
        run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);
    let mut scrolled_probe = FoldShapeProbe::default();
    for cs in &out_scrolled.shapes {
        collect_fold_shapes(&cs.shape, collapsed_bg, fold_border, &mut scrolled_probe);
    }
    assert!(
        scrolled_probe.fold_frame_segments >= 3,
        "partially scrolled expanded fold must keep clipped rails and visible bottom cap, got {}",
        scrolled_probe.fold_frame_segments
    );
}

#[test]
fn w18_ui_21_context_menu_centers_vertically_around_cursor() {
    let script = sample_script(45);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1440.0, 900.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // Right-click in the lower half of a 1440x900 window (y = 650). Menu must open vertically
    // centered around y = 650 (not flipped upward with `Delete Lines` sitting under the cursor).
    let click_pos = Pos2::new(220.0, 650.0);
    let rclick = vec![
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
    ];
    let _ = run_grid_frame(&ctx, screen, rclick, &script, &mut state, None, &pal, &cat);
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    let mut texts = Vec::new();
    for cs in &out.shapes {
        flatten_grid_texts(&cs.shape, &mut texts);
    }
    let first_r = texts
        .iter()
        .find(|(_, _, t)| t == "Insert (before)")
        .map(|(p, sz, _)| Rect::from_min_size(*p, *sz))
        .expect("Insert (before) label in context menu");
    let del_r = texts
        .iter()
        .find(|(_, _, t)| t == "Delete Lines")
        .map(|(p, sz, _)| Rect::from_min_size(*p, *sz))
        .expect("Delete Lines label in context menu");
    let popup_rect = Rect::from_min_max(
        Pos2::new(first_r.left() - 36.0, first_r.top() - 8.0),
        Pos2::new(del_r.right() + 36.0, del_r.bottom() + 8.0),
    );
    assert!(
        popup_rect.top() < 650.0 && popup_rect.bottom() > 750.0,
        "W18-UI-21: context menu must center vertically around cursor y=650 (popup={popup_rect:?}, delete={del_r:?})"
    );
    assert!(
        del_r.top() > 690.0,
        "Delete Lines must sit far below the right-click cursor y=650, got {del_r:?}"
    );
}

#[test]
fn n26_strip_extradata_prefix_loops_over_all_leading_prefixes() {
    let mut out = String::new();
    let mut offsets = Vec::new();
    let raw = "{=0}{=1}{\\b1}Hello";

    let cfg_show = GridDisplayConfig {
        mode: TagDisplayMode::Show,
        ..GridDisplayConfig::default()
    };
    format_grid_row_text(
        raw,
        &cfg_show,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut offsets,
    );
    assert_eq!(
        out, "{\\b1}Hello",
        "Show mode must strip all leading {{=<id>}} prefixes"
    );
    assert_eq!(offsets, [] as [u16; 0]);

    let cfg_simplify = GridDisplayConfig {
        mode: TagDisplayMode::Simplify,
        ..GridDisplayConfig::default()
    };
    format_grid_row_text(
        raw,
        &cfg_simplify,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut offsets,
    );
    assert_eq!(
        out, "Hello",
        "Simplify mode must strip all leading prefixes and tags"
    );
    assert_eq!(offsets, vec![0]);

    let cfg_hide = GridDisplayConfig {
        mode: TagDisplayMode::Hide,
        ..GridDisplayConfig::default()
    };
    format_grid_row_text(
        raw,
        &cfg_hide,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut offsets,
    );
    assert_eq!(
        out, "Hello",
        "Hide mode must strip all leading prefixes and tags"
    );
    assert_eq!(offsets, [] as [u16; 0]);

    // Malformed `{=abc}` must not loop forever and is not an extradata prefix.
    format_grid_row_text(
        "{=abc}Keep",
        &cfg_show,
        HiddenTagMarker::AegisubCircle,
        false,
        &mut out,
        &mut offsets,
    );
    assert_eq!(out, "{=abc}Keep");
}

#[test]
fn n26_quick_filter_ignores_extradata_prefixes() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "{=0}Alpha line"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(200),
            AssTime::from_cs(400),
            "{=0}{=1}Beta line",
        ),
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);

    state.filter.text = "0".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(
        state.model.visible_row_count(),
        0,
        "Typing `0` must not match `{{=0}}` extradata prefixes"
    );

    state.filter.text = "=0".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(
        state.model.visible_row_count(),
        0,
        "Typing `=0` must not match `{{=0}}` extradata prefixes"
    );

    state.filter.text = "=1".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(
        state.model.visible_row_count(),
        0,
        "Typing `=1` must not match chained `{{=0}}{{=1}}` prefixes"
    );

    state.filter.text = "alpha".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(state.model.visible_row_count(), 1);
    assert_eq!(state.model.logical_row_at_visible(0), Some(0));

    // Incremental update with text_override carrying `{=0}` must also ignore the prefix.
    state.filter.text = "0".to_owned();
    state.apply_quick_filter(&script);
    state.update_quick_filter_row(&script, 0, Some("{=0}{=2}Gamma line"));
    assert_eq!(
        state.model.visible_row_count(),
        0,
        "Incremental quick filter update must strip extradata prefixes from override text"
    );
}

#[test]
fn second_column_repaints_same_time_style_change_and_undo() {
    let row = |style: &str, text: &str| {
        let mut ev = AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), text);
        ev.set_style_str(style);
        ev
    };
    let mut main = ScriptFile::new_default();
    main.ensure_events_section_mut()
        .insert_event(0, row("OP-A", r"{\k20}Main"));
    let mut secondary = ScriptFile::new_default();
    let sec = secondary.ensure_events_section_mut();
    sec.insert_event(0, row("OP-A", r"{\k20}Alpha"));
    sec.insert_event(1, row("OP-B", r"{\k20}Beta"));
    let mut second = second_sub::SecondSubController::from_script_classified(
        secondary,
        None,
        second_sub::SecondSubFormat::Ass,
    );
    let mut state = SubtitleGridState::default();
    state.sync_from_script(&main);
    state.model.columns.second = true;
    state.display_cfg.mode = TagDisplayMode::Hide;
    let ctx = egui::Context::default();
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    for (style, expected) in [("OP-A", "Alpha"), ("OP-B", "Beta"), ("OP-A", "Alpha")] {
        let ev = main.ensure_events_section_mut().get_event_mut(0).unwrap();
        ev.set_style_str(style);
        state.sync_row(0, ev);
        second.sync_main_classes_from(state.model.line_class_index());
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 220.0))),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_subtitle_grid_with_second_sub(
                        ui,
                        &main,
                        &mut state,
                        None,
                        Some(&second),
                        &pal,
                        &cat,
                    );
                });
            },
        );
        output.textures_delta.clear();
        let mut texts = Vec::new();
        for cs in &output.shapes {
            flatten_grid_texts(&cs.shape, &mut texts);
        }
        assert!(
            texts.iter().any(|(_, _, t)| t == expected),
            "{style}: {texts:?}"
        );
    }
}

#[test]
fn n26_second_column_formats_extradata_and_tags_by_display_mode() {
    let mut main_script = ScriptFile::new_default();
    let msec = main_script.ensure_events_section_mut();
    msec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(100), AssTime::from_cs(300), "Main line 1"),
    );

    let mut sec_script = ScriptFile::new_default();
    let ssec = sec_script.ensure_events_section_mut();
    ssec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(100),
            AssTime::from_cs(300),
            "{=0}{=1}{\\b1}Second line 1",
        ),
    );
    let second_sub = second_sub::SecondSubController::from_script(
        sec_script,
        None,
        second_sub::SecondSubFormat::Ass,
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&main_script);
    state.model.columns.second = true;

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 220.0));

    let run_once = |state: &mut SubtitleGridState| -> Vec<(Pos2, Vec2, String)> {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let _ = show_subtitle_grid_with_second_sub(
                        ui,
                        &main_script,
                        state,
                        None,
                        Some(&second_sub),
                        &pal,
                        &cat,
                    );
                });
            },
        );
        out.textures_delta.clear();
        let mut texts = Vec::new();
        for cs in &out.shapes {
            flatten_grid_texts(&cs.shape, &mut texts);
        }
        texts
    };

    // Simplify mode: strips `{=0}{=1}` and `{\b1}`, leaving `"Second line 1"`.
    state.display_cfg.mode = TagDisplayMode::Simplify;
    state.invalidate_tag_display_mode();
    let texts_simp = run_once(&mut state);
    assert!(
        texts_simp.iter().any(|(_, _, t)| t == "Second line 1"),
        "Simplify mode Second column must render formatted text without {{=0}}/tags, got: {texts_simp:?}"
    );
    assert!(
        !texts_simp
            .iter()
            .any(|(_, _, t)| t.contains("{=0}") || t.contains("\\b1")),
        "Simplify mode Second column must not leak raw extradata/tags, got: {texts_simp:?}"
    );

    // Hide mode: also strips `{=0}{=1}` and `{\b1}`.
    state.display_cfg.mode = TagDisplayMode::Hide;
    state.invalidate_tag_display_mode();
    let texts_hide = run_once(&mut state);
    assert!(
        texts_hide.iter().any(|(_, _, t)| t == "Second line 1"),
        "Hide mode Second column must render formatted text, got: {texts_hide:?}"
    );

    // Show mode: strips `{=0}{=1}` extradata prefix but preserves `{\b1}` tag.
    state.display_cfg.mode = TagDisplayMode::Show;
    state.invalidate_tag_display_mode();
    let texts_show = run_once(&mut state);
    assert!(
        texts_show
            .iter()
            .any(|(_, _, t)| t == "{\\b1}Second line 1"),
        "Show mode Second column must strip extradata prefix and keep override tags, got: {texts_show:?}"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn n25_ctx_row_no_double_right_pad_and_fold_submenu_measured() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat_vi = Catalog::for_locale(Locale::Vi);

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "Line 1"),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(AssTime::from_cs(200), AssTime::from_cs(400), "Line 2"),
    );

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    // Use an exact menu width tailored to a no-shortcut label so double right-pad clips it.
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );

    let click_pos = Pos2::new(220.0, 40.0);
    let rclick = vec![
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
    ];
    let _ = run_grid_frame(
        &ctx, screen, rclick, &script, &mut state, None, &pal, &cat_vi,
    );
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

    // Check that no-shortcut row label clip is NOT reduced by 2 * GRID_CTX_RIGHT_PAD (16 px).
    // Find a no-shortcut label in the menu and inspect its ClippedShape clip_rect vs the menu rect.
    let target_label = cat_vi
        .get("grid-ctx-insert-smart")
        .unwrap_or("Insert (before) (smart timing)");
    let mut found_clip: Option<(Rect, Pos2, Vec2)> = None;
    for cs in &out.shapes {
        if let Shape::Text(ts) = &cs.shape
            && ts.galley.text() == target_label
        {
            found_clip = Some((cs.clip_rect, ts.pos, ts.galley.size()));
        }
    }
    let (clip_rect, label_pos, label_sz) =
        found_clip.expect("no-shortcut label should be painted in context menu");
    // Default menu_w is 250.0 and GRID_CTX_TEXT_LEFT is 35.0, so row_right = label_pos.x - 35 + 250.
    // Single GRID_CTX_RIGHT_PAD leaves 8 px on the right; double subtraction leaves 16 px.
    let row_right = (label_pos.x - 35.0) + 250.0;
    let right_margin = row_right - clip_rect.right();
    assert!(
        (right_margin - 8.0).abs() <= 1.0,
        "N25(1): no-shortcut row right margin should be 8 px (single GRID_CTX_RIGHT_PAD), got {right_margin} (clip_right={}, row_right={}, label_end={})",
        clip_rect.right(),
        row_right,
        label_pos.x + label_sz.x
    );

    // Now hover the Folding submenu trigger to open it and verify the longest VI label is not clipped.
    let mut texts = Vec::new();
    for cs in &out.shapes {
        flatten_grid_texts(&cs.shape, &mut texts);
    }
    let fold_trigger = cat_vi.get("grid-ctx-folding").unwrap_or("Folding");
    let (fold_pos, fold_sz, _) = texts
        .iter()
        .find(|(_, _, t)| t == fold_trigger)
        .expect("Folding trigger in context menu");
    let hover_pt = Pos2::new(fold_pos.x + fold_sz.x * 0.5, fold_pos.y + fold_sz.y * 0.5);
    let _ = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerMoved(hover_pt)],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );
    let (out_sub, _) = run_grid_frame(
        &ctx,
        screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat_vi,
    );

    let longest_fold_label = cat_vi
        .get("grid-ctx-fold-create")
        .unwrap_or("Create Fold from Selection");
    let mut fold_item_clip: Option<(Rect, Pos2, Vec2)> = None;
    for cs in &out_sub.shapes {
        if let Shape::Text(ts) = &cs.shape
            && ts.galley.text() == longest_fold_label
        {
            fold_item_clip = Some((cs.clip_rect, ts.pos, ts.galley.size()));
        }
    }
    let (fclip, fpos, fsz) =
        fold_item_clip.expect("Folding submenu longest item should be painted");
    assert!(
        fclip.right() >= fpos.x + fsz.x - 0.5,
        "N25(1): Folding submenu clipped `{longest_fold_label}`: clip_right={} < text_right={}",
        fclip.right(),
        fpos.x + fsz.x
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn n25_fold_badge_clips_shortens_and_reserves_text_clip_across_widths() {
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "This is a very long collapsed fold header line that should not draw under the badge",
        ),
    );
    for i in 1u32..=5 {
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(i * 200),
                AssTime::from_cs((i + 1) * 200),
                format!("Folded child {i}"),
            ),
        );
    }

    let mut state = SubtitleGridState::default();
    state.sync_from_script(&script);
    state.model.set_folds(vec![grid_model::FoldRange {
        id: 1,
        start: 0,
        end: 5,
        collapsed: true,
    }]);

    // Prime ascii_galleys by running one frame.
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(960.0, 240.0));
    let _ = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // 1. Direct badge geometry test across narrow and wide column widths with hidden_count = 1000.
    let col_cx = 100.0_f32;
    let cy = 40.0_f32;
    for &col_w in &[20.0_f32, 38.0, 44.0, 58.0, 120.0] {
        let mut shapes = Vec::new();
        state.push_fold_badge_for_bench(
            &mut shapes,
            1000,
            col_cx,
            cy,
            col_w,
            22.0,
            1.0,
            Color32::from_rgb(80, 120, 200),
            Color32::from_rgb(80, 120, 200),
            Color32::WHITE,
        );
        for sh in &shapes {
            match sh {
                Shape::Rect(rs) => {
                    assert!(
                        rs.rect.left() >= col_cx && rs.rect.right() <= col_cx + col_w,
                        "N25(2): pill rect {:?} spills outside [{col_cx}, {}] at col_w={col_w}",
                        rs.rect,
                        col_cx + col_w
                    );
                }
                Shape::Text(ts) => {
                    let glyph_right = ts.pos.x + ts.galley.size().x;
                    assert!(
                        ts.pos.x >= col_cx && glyph_right <= col_cx + col_w,
                        "N25(2): pill glyph {:?} at [{}, {}] spills outside [{col_cx}, {}] at col_w={col_w}",
                        ts.galley.text(),
                        ts.pos.x,
                        glyph_right,
                        col_cx + col_w
                    );
                }
                _ => {}
            }
        }
    }

    // 2. Full grid render: on a collapsed fold row with long text, the text galley clip_rect
    // must end BEFORE the fold pill's left edge so text does not draw under the pill.
    let narrow_screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(480.0, 240.0));
    let (out, _) = run_grid_frame(
        &ctx,
        narrow_screen,
        vec![],
        &script,
        &mut state,
        None,
        &pal,
        &cat,
    );
    let mut text_clip_right: Option<f32> = None;
    let mut pill_left: Option<f32> = None;
    let fold_border_col = rgba(pal.grid_fold_frame_border);
    for cs in &out.shapes {
        match &cs.shape {
            Shape::Text(ts)
                if ts
                    .galley
                    .text()
                    .starts_with("This is a very long collapsed") =>
            {
                text_clip_right = Some(cs.clip_rect.right());
            }
            Shape::Rect(rs)
                if rs.fill == fold_border_col
                    && rs.rect.width() >= 12.0
                    && rs.rect.height() <= 20.0 =>
            {
                pill_left = Some(rs.rect.left());
            }
            Shape::Vec(v) => {
                for sub in v {
                    if let Shape::Rect(rs) = sub
                        && rs.fill == fold_border_col
                        && rs.rect.width() >= 12.0
                        && rs.rect.height() <= 20.0
                    {
                        pill_left = Some(rs.rect.left());
                    }
                    if let Shape::Text(ts) = sub
                        && ts
                            .galley
                            .text()
                            .starts_with("This is a very long collapsed")
                    {
                        text_clip_right = Some(cs.clip_rect.right());
                    }
                }
            }
            _ => {}
        }
    }
    let p_left = pill_left.expect("collapsed fold pill rect should be painted");
    let t_clip_r = text_clip_right.expect("collapsed fold header text should be painted");
    assert!(
        t_clip_r <= p_left + 0.5,
        "N25(2): collapsed fold row text clip_right ({t_clip_r}) must reserve pill width (pill_left={p_left})"
    );
}

/// W22 D19: a Style name wider than its column ends in "…" inside the cell (Aegisub's grid
/// does the same); before W22 it was cut mid-letter at the column edge with no marker.
#[test]
fn w22_d19_cut_style_name_ends_in_ellipsis_inside_the_cell() {
    fn walk(clip: Rect, shape: &Shape, out: &mut Vec<(Rect, egui::epaint::TextShape)>) {
        match shape {
            Shape::Text(ts) => out.push((clip, ts.clone())),
            Shape::Vec(v) => {
                for s in v {
                    walk(clip, s, out);
                }
            }
            _ => {}
        }
    }
    let long = "TieuDe Dai Ten Kieu Rat Dai Rat Rat Dai Nua Cho Chac";
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    let mut ev = AssEvent::dialogue(AssTime::from_cs(0), AssTime::from_cs(200), "hello");
    ev.set_style(long.to_owned());
    sec.insert_event(0, ev);
    let mut state = SubtitleGridState {
        row_height: 20.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 300.0));
    let mut out = None;
    for _ in 0..4 {
        out = Some(run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat).0);
    }
    let out = out.expect("frame");
    let mut texts = Vec::new();
    for cs in &out.shapes {
        walk(cs.clip_rect, &cs.shape, &mut texts);
    }
    // The Style header gives the column's left edge; the Text header its right edge.
    let header_x = |name: &str| {
        texts
            .iter()
            .find(|(_, t)| t.galley.text() == name)
            .map_or_else(
                || panic!("header {name:?} painted"),
                |(_, t)| t.visual_bounding_rect().left(),
            )
    };
    let (style_left, text_left) = (header_x("Style"), header_x("Text"));
    let (clip, cell) = texts
        .iter()
        .find(|(_, t)| t.galley.text() == long)
        .cloned()
        .expect("style cell text painted");
    let shown: String = cell
        .galley
        .rows
        .iter()
        .flat_map(|r| r.glyphs.iter().map(|g| g.chr))
        .collect();
    assert!(
        shown.ends_with('\u{2026}') && shown.len() < long.len(),
        "a cut style name must end in \u{2026}: shown {shown:?}"
    );
    let r = cell.visual_bounding_rect();
    assert!(
        r.left() >= style_left - 6.0 && r.right() <= text_left - 2.0,
        "cut name {r:?} must stay inside the Style cell ({style_left}..{text_left}), clip {clip:?}"
    );
    assert_eq!(cell.galley.rows.len(), 1, "the cut name stays on one line");
}

#[test]
fn w24_n4_quick_filter_escape_clears_and_closes_and_enter_steps_matches() {
    use egui_kittest::Harness;
    use egui_kittest::kittest::Queryable as _;

    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for (i, text) in [
        "First match line",
        "Unrelated row",
        "Second match line",
        "Third match line",
    ]
    .iter()
    .enumerate()
    {
        #[allow(clippy::cast_possible_truncation)]
        let s = (i as u32) * 100;
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(s),
                AssTime::from_cs(s + 90),
                (*text).to_owned(),
            ),
        );
    }

    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.filter.open = true;
    state.filter.text = "match".to_owned();
    state.apply_quick_filter(&script);
    assert_eq!(state.model.visible_row_count(), 3);
    state.model.click(0);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let shared = std::rc::Rc::new(std::cell::RefCell::new((state, Vec::<GridAction>::new())));
    let shared_ui = std::rc::Rc::clone(&shared);
    let mut inited = false;
    let mut harness = Harness::builder()
        .with_size(Vec2::new(900.0, 320.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut g = shared_ui.borrow_mut();
            if let Some(act) = show_subtitle_grid(ui, &script, &mut g.0, None, &pal, &cat) {
                g.1.push(act);
            }
        });
    harness.run();

    // Focus the filter text widget via AccessKit/pointer click on the "match" edit.
    let filter_node = harness
        .query_all_by_value("match")
        .next()
        .expect("quick filter Text input should render");
    filter_node.click();
    harness.run();

    // Enter advances through visible matches: row 0 -> row 2 -> row 3 -> wraps to row 0.
    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        shared.borrow().0.model.active_row(),
        Some(2),
        "#N4: Enter inside Quick Filter must advance to next visible matching row"
    );

    harness.key_press(egui::Key::Enter);
    harness.run();
    assert_eq!(
        shared.borrow().0.model.active_row(),
        Some(3),
        "#N4: second Enter must advance to third matching row"
    );

    // Shift+Enter steps backward: row 3 -> row 2.
    harness.key_press_modifiers(egui::Modifiers::SHIFT, egui::Key::Enter);
    harness.run();
    assert_eq!(
        shared.borrow().0.model.active_row(),
        Some(2),
        "#N4: Shift+Enter inside Quick Filter must step back to previous visible matching row"
    );

    // Escape while Quick Filter input has focus must clear filter AND close bar cleanly.
    harness.key_press(egui::Key::Escape);
    harness.run();
    let g = shared.borrow();
    assert!(
        !g.0.filter.open,
        "#N4: Escape inside Quick Filter must close the filter bar"
    );
    assert!(
        !g.0.filter.is_active(),
        "#N4: Escape inside Quick Filter must clear active filter terms"
    );
    assert_eq!(
        g.0.model.visible_row_count(),
        4,
        "#N4: clearing filter on Escape must restore all 4 rows"
    );
}

fn find_fold_pill_rect(shapes: &[egui::epaint::ClippedShape], border: Color32) -> Option<Rect> {
    let matches_pill = |rs: &egui::epaint::RectShape| {
        rs.fill == border && rs.rect.width() >= 12.0 && rs.rect.height() <= 20.0
    };
    let mut found = None;
    for cs in shapes {
        match &cs.shape {
            Shape::Rect(rs) if matches_pill(rs) => found = Some(rs.rect),
            Shape::Vec(v) => {
                for sub in v {
                    if let Shape::Rect(rs) = sub
                        && matches_pill(rs)
                    {
                        found = Some(rs.rect);
                    }
                }
            }
            _ => {}
        }
    }
    found
}

#[test]
fn w24_n5_clicking_collapsed_fold_pill_badge_toggles_fold_expand() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..4u32 {
        let s = i * 100;
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(s),
                AssTime::from_cs(s + 90),
                format!("Line {}", i + 1),
            ),
        );
    }

    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.click(1);
    state.model.shift_click(3);
    assert!(state.model.create_fold_from_selection());
    let _ = state.model.collapse_all_folds();
    assert_eq!(state.model.visible_row_count(), 2);

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 260.0));
    let (out, _) = run_grid_frame(&ctx, screen, vec![], &script, &mut state, None, &pal, &cat);

    // Locate the painted `[+2]` pill rectangle on the collapsed fold header row.
    let pill = find_fold_pill_rect(&out.shapes, rgba(pal.grid_fold_frame_border))
        .expect("collapsed fold [+2] pill rect must be painted");
    let center = pill.center();

    // Primary-click directly on the `[+2]` pill center.
    let (_, act_down) = run_grid_frame(
        &ctx,
        screen,
        vec![
            egui::Event::PointerMoved(center),
            egui::Event::PointerButton {
                pos: center,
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
    let (_, act_up) = run_grid_frame(
        &ctx,
        screen,
        vec![egui::Event::PointerButton {
            pos: center,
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
    let emitted = act_up.or(act_down);
    assert_eq!(
        emitted,
        Some(GridAction::FoldChanged),
        "#N5: clicking collapsed [+2] fold pill must emit FoldChanged"
    );
    assert_eq!(
        state.model.visible_row_count(),
        4,
        "#N5: clicking collapsed [+2] fold pill must expand the fold"
    );
}

#[test]
fn w24_closeout_empty_quick_filter_hides_folded_count_badge() {
    use egui_kittest::kittest::Queryable as _;
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..5u32 {
        let s = i * 100;
        sec.insert_event(
            i as usize,
            AssEvent::dialogue(
                AssTime::from_cs(s),
                AssTime::from_cs(s + 90),
                format!("Line {}", i + 1),
            ),
        );
    }

    let mut state = SubtitleGridState {
        row_height: 22.0,
        ..Default::default()
    };
    state.sync_from_script(&script);
    state.model.click(0);
    state.model.shift_click(2);
    assert!(state.model.create_fold_from_selection());
    let _ = state.model.collapse_all_folds();
    assert_eq!(state.model.visible_row_count(), 3);
    state.filter.open = true;
    assert!(!state.filter.is_active());

    let pal = theme::palette(ThemeSpec::Light);
    let cat = Catalog::for_locale(Locale::En);
    let fonts = ui_theme::build_font_definitions(&ui_theme::FontConfig::default());
    let shared = std::rc::Rc::new(std::cell::RefCell::new(state));
    let shared_ui = std::rc::Rc::clone(&shared);
    let mut inited = false;
    let script_ui = script.clone();
    let mut h = Harness::builder()
        .with_size(Vec2::new(900.0, 300.0))
        .with_accessibility_check(false)
        .build_ui(move |ui| {
            if !inited {
                ui.ctx().set_fonts(fonts.clone());
                inited = true;
            }
            let mut st = shared_ui.borrow_mut();
            let _ = show_subtitle_grid(ui, &script_ui, &mut st, None, &pal, &cat);
        });
    h.run();
    assert!(
        h.query_by_label("3/5").is_none(),
        "BUG 4B: empty Quick Filter (is_active=false) with collapsed fold must NOT display misleading '3/5' filter badge"
    );

    // Once an actual filter query is active, the match counter badge MUST appear.
    {
        let mut st = shared.borrow_mut();
        st.filter.text = "Line 5".to_owned();
        st.apply_quick_filter(&script);
    }
    h.run();
    assert!(
        h.query_by_label("1/5").is_some(),
        "active Quick Filter must display '1/5' match counter badge"
    );
}
