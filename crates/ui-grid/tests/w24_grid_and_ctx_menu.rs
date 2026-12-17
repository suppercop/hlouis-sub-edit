//! Wave 24 RED -> GREEN regression tests for `ui-grid` and context menu behavior.

use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::{Color32, Pos2, Rect, Vec2};
use grid_model::ColumnVisibility;
use i18n_catalog::{Catalog, Locale};
use second_sub::{SecondSubController, SecondSubFormat};
use theme::ThemeSpec;
use ui_grid::{GridAction, SubtitleGridState, show_subtitle_grid_with_second_sub};

fn setup_grid(rows: usize) -> (ScriptFile, SubtitleGridState) {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..rows {
        let idx = u32::try_from(i).unwrap_or(0);
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(idx * 100),
                AssTime::from_cs(idx * 100 + 80),
                format!("Row {i}"),
            ),
        );
    }
    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);
    (script, state)
}

#[allow(clippy::too_many_arguments)]
fn run_frame_with_max_h(
    ctx: &egui::Context,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    second_sub: Option<&SecondSubController>,
    pal: &theme::Palette,
    cat: &Catalog,
    screen_size: Vec2,
    max_h: f32,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Option<GridAction>) {
    let raw = egui::RawInput {
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, screen_size)),
        events,
        ..Default::default()
    };
    let mut action = None;
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let w = ui.available_width();
            ui.allocate_ui(Vec2::new(w, max_h), |ui| {
                action = show_subtitle_grid_with_second_sub(
                    ui, script, state, None, second_sub, pal, cat,
                );
            });
        });
    });
    out.textures_delta.clear();
    (out, action)
}

fn run_frame(
    ctx: &egui::Context,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    pal: &theme::Palette,
    cat: &Catalog,
    screen_size: Vec2,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Option<GridAction>) {
    run_frame_with_max_h(
        ctx,
        script,
        state,
        None,
        pal,
        cat,
        screen_size,
        screen_size.y * 0.8,
        events,
    )
}

fn right_click_events(pos: Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

fn left_click_events(pos: Pos2) -> Vec<egui::Event> {
    vec![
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
    ]
}

fn key_events(key: egui::Key, shift: bool) -> Vec<egui::Event> {
    let modifiers = egui::Modifiers {
        shift,
        ..Default::default()
    };
    vec![
        egui::Event::ModifiersChanged(modifiers),
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        },
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: false,
            repeat: false,
            modifiers,
        },
    ]
}

fn has_galley_text(out: &egui::FullOutput, needle: &str) -> bool {
    ui_theme::galley_check::text_galleys(&out.shapes)
        .iter()
        .any(|g| g.job.text.contains(needle))
}

fn find_exact_galley_rect(out: &egui::FullOutput, exact: &str) -> Option<Rect> {
    for clipped in &out.shapes {
        if let egui::Shape::Text(t) = &clipped.shape
            && t.galley.job.text == exact
        {
            return Some(Rect::from_min_size(t.pos, t.galley.size()));
        }
    }
    None
}

fn find_exact_galley_colored(out: &egui::FullOutput, exact: &str) -> Option<(Rect, Color32)> {
    for clipped in &out.shapes {
        if let egui::Shape::Text(t) = &clipped.shape
            && t.galley.job.text == exact
        {
            let col = t.override_text_color.unwrap_or(t.fallback_color);
            return Some((Rect::from_min_size(t.pos, t.galley.size()), col));
        }
    }
    None
}

fn wcag_contrast_ratio(fg: Color32, bg: Color32) -> f32 {
    fn lin(c: u8) -> f32 {
        let s = f32::from(c) / 255.0;
        if s <= 0.04045 {
            s / 12.92
        } else {
            ((s + 0.055) / 1.055).powf(2.4)
        }
    }
    fn rel_lum(c: Color32) -> f32 {
        0.2126 * lin(c.r()) + 0.7152 * lin(c.g()) + 0.0722 * lin(c.b())
    }
    let l1 = rel_lum(fg);
    let l2 = rel_lum(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

#[test]
fn w24_03_right_click_unselected_row_selects_it_and_preserves_multi_selection() {
    let (script, mut state) = setup_grid(8);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Vec2::new(900.0, 600.0);

    state.model.click(0);
    let (out0, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let row4_rect = find_exact_galley_rect(&out0, "Row 4").expect("Row 4 visible");

    // 1. Right-click unselected row 4 -> must select row 4 alone and emit SelectionChanged.
    let (out_rc, act_rc) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(row4_rect.center()),
    );
    assert_eq!(
        act_rc,
        Some(GridAction::SelectionChanged { active: Some(4) }),
        "right-clicking an unselected row must select it and emit SelectionChanged"
    );
    assert_eq!(state.model.selected_indices(), vec![4]);
    assert_eq!(state.model.active_row(), Some(4));
    let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out_menu, "Delete Lines") || has_galley_text(&out_rc, "Delete Lines"),
        "context menu must open after right-clicking row 4"
    );

    // 2. Dismiss menu, establish multi-selection [1, 2, 3], then right-click row 2 ->
    //    existing multi-selection MUST be preserved untouched.
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        key_events(egui::Key::Escape, false),
    );
    state.model.click(1);
    state.model.shift_click(3);
    assert_eq!(state.model.selected_indices(), vec![1, 2, 3]);
    let row2_rect = find_exact_galley_rect(&out0, "Row 2").expect("Row 2 visible");
    let (_, act_multi) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(row2_rect.center()),
    );
    assert_eq!(
        act_multi, None,
        "right-clicking an already-selected row must not replace selection"
    );
    assert_eq!(
        state.model.selected_indices(),
        vec![1, 2, 3],
        "multi-selection must remain [1, 2, 3]"
    );
    let (out_multi_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out_multi_menu, "Delete Lines"),
        "context menu must open over already-selected multi-row selection"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w24_04_right_click_empty_space_opens_ctx_menu_safely() {
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let screen = Vec2::new(900.0, 600.0);

    // A. Right-click empty area below 2 rendered rows -> opens menu, row actions disabled,
    //    Quick Filter... and Paste Lines stay enabled.
    {
        let (script, mut state) = setup_grid(2);
        state.has_video = true;
        state.model.click(0);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            right_click_events(Pos2::new(220.0, 240.0)),
        );
        let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        assert!(
            has_galley_text(&out_menu, "Quick Filter..."),
            "right-clicking empty area below rows must open context menu"
        );

        let delete_rect = find_exact_galley_rect(&out_menu, "Delete Lines").expect("Delete row");
        let (_, act_del) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(delete_rect.center()),
        );
        assert_eq!(
            act_del, None,
            "Delete Lines must be disabled when menu opened on empty space"
        );

        let split_rect = find_exact_galley_rect(&out_menu, "Split lines before current frame")
            .expect("Split before row");
        let (_, act_split) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(split_rect.center()),
        );
        assert_eq!(
            act_split, None,
            "Split before current frame must be disabled on empty space even when has_video=true"
        );

        let filter_rect =
            find_exact_galley_rect(&out_menu, "Quick Filter...").expect("Quick Filter row");
        let (_, act_filter) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(filter_rect.center()),
        );
        assert_eq!(
            act_filter,
            Some(GridAction::Command("grid/filter/toggle")),
            "Quick Filter... must stay enabled on empty-space right-click"
        );
    }

    // B. Right-click 0-visible-row filtered grid -> opens menu, Quick Filter enabled,
    //    Insert & Paste blocked.
    {
        let (script, mut state) = setup_grid(5);
        state.model.set_filter_mask(Some(vec![0; 5]));
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            right_click_events(Pos2::new(220.0, 140.0)),
        );
        let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        assert!(
            has_galley_text(&out_menu, "Quick Filter..."),
            "right-clicking 0-row filtered grid must open context menu"
        );
        let paste_rect = find_exact_galley_rect(&out_menu, "Paste Lines").expect("Paste Lines row");
        let (_, act_paste) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(paste_rect.center()),
        );
        assert_eq!(
            act_paste, None,
            "Paste Lines must be disabled when active filter hides all rows"
        );
        let insert_rect =
            find_exact_galley_rect(&out_menu, "Insert (before)").expect("Insert before row");
        let (_, act_ins) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(insert_rect.center()),
        );
        assert_eq!(
            act_ins, None,
            "Insert must be disabled under 0-visible-row filter"
        );
    }

    // C. Right-click empty unfiltered script (0 rows) -> Insert (before) and Paste Lines enabled.
    {
        let (script, mut state) = setup_grid(0);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            right_click_events(Pos2::new(220.0, 140.0)),
        );
        let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let insert_rect =
            find_exact_galley_rect(&out_menu, "Insert (before)").expect("Insert before row");
        let (_, act_ins) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            left_click_events(insert_rect.center()),
        );
        assert_eq!(
            act_ins,
            Some(GridAction::Command("subtitle/insert/before")),
            "Insert (before) must work on empty unfiltered script"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w24_11_ctx_menu_enable_predicates_and_no_split_shortcut_collision() {
    let (script, mut state) = setup_grid(6);
    state.has_video = true;
    // Filter hides row 2 while rows 1 and 3 are selected -> cannot create fold across hidden row 2.
    state.model.set_filter_mask(Some(vec![1, 1, 0, 1, 1, 1]));
    state.model.click(1);
    state.model.shift_click(3);

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Vec2::new(900.0, 700.0);

    let (out0, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let row1_rect = find_exact_galley_rect(&out0, "Row 1").expect("Row 1 visible");
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(row1_rect.center()),
    );
    let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);

    // Audit #11: Duplicate Lines owns Ctrl+D; Split before/after must NOT show colliding Ctrl+D / Ctrl+Shift+D.
    let dup_rect =
        find_exact_galley_rect(&out_menu, "Duplicate Lines").expect("Duplicate Lines row");
    let split_before_rect = find_exact_galley_rect(&out_menu, "Split lines before current frame")
        .expect("Split before");
    let split_after_rect =
        find_exact_galley_rect(&out_menu, "Split lines after current frame").expect("Split after");
    let ctrl_d_rects: Vec<Rect> = out_menu
        .shapes
        .iter()
        .filter_map(|cs| match &cs.shape {
            egui::Shape::Text(t) if t.galley.job.text == "Ctrl+D" => {
                Some(Rect::from_min_size(t.pos, t.galley.size()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        ctrl_d_rects.len(),
        1,
        "Ctrl+D shortcut must appear once (on Duplicate Lines), got {ctrl_d_rects:?}"
    );
    assert!(
        (ctrl_d_rects[0].center().y - dup_rect.center().y).abs() < 6.0,
        "Ctrl+D must sit on Duplicate Lines row ({dup_rect:?}), got {:?}",
        ctrl_d_rects[0]
    );
    assert!(
        (ctrl_d_rects[0].center().y - split_before_rect.center().y).abs() > 8.0,
        "Split lines before current frame must not display Ctrl+D"
    );
    assert!(
        find_exact_galley_rect(&out_menu, "Ctrl+Shift+D")
            .is_none_or(|r| (r.center().y - split_after_rect.center().y).abs() > 8.0),
        "Split lines after current frame must not display colliding Ctrl+Shift+D"
    );

    // Open Folding submenu when there are 0 folds and row 2 is filtered out between [1, 3].
    let folding_rect = find_exact_galley_rect(&out_menu, "Folding").expect("Folding row");
    let mut out_sub = out_menu;
    for _ in 0..4 {
        (out_sub, _) = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            vec![egui::Event::PointerMoved(folding_rect.center())],
        );
    }

    let create_fold_rect =
        find_exact_galley_rect(&out_sub, "Create Fold from Selection").expect("Create Fold row");
    let (_, act_create) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(create_fold_rect.center()),
    );
    assert_eq!(
        act_create, None,
        "Create Fold from Selection must be disabled when active filter hides intermediate row 2"
    );

    let toggle_fold_rect = find_exact_galley_rect(&out_sub, "Toggle Fold").expect("Toggle Fold");
    let (_, act_toggle) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(toggle_fold_rect.center()),
    );
    assert_eq!(
        act_toggle, None,
        "Toggle Fold must be disabled when there are no folds"
    );

    let expand_all_rect =
        find_exact_galley_rect(&out_sub, "Expand All Folds").expect("Expand All Folds");
    let (_, act_expand) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(expand_all_rect.center()),
    );
    assert_eq!(
        act_expand, None,
        "Expand All Folds must be disabled when there are no folds"
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn w24_13_l3_horizontal_scroll_syncs_header_and_rows() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..8usize {
        let idx = u32::try_from(i).unwrap_or(0);
        let mut ev = AssEvent::dialogue(
            AssTime::from_cs(idx * 100),
            AssTime::from_cs(idx * 100 + 80),
            format!("Row {i}"),
        );
        if i == 0 {
            ev.set_layer(1);
            ev.set_name("LeadActor");
            ev.set_effect("Karaoke");
            ev.set_margin_l(12);
            ev.set_margin_r(12);
            ev.set_margin_v(20);
        }
        sec.insert_event(i, ev);
    }
    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);
    // Show all optional columns so fixed columns exceed narrow 560px grid width.
    state.model.columns = ColumnVisibility {
        layer: true,
        start: true,
        end: true,
        cps: true,
        style: true,
        actor: true,
        effect: true,
        margin_l: true,
        margin_r: true,
        margin_v: true,
        second: false,
        ..ColumnVisibility::default()
    };
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Vec2::new(560.0, 360.0);

    let (out0, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let hdr_start_0 = find_exact_galley_rect(&out0, "Start").expect("Start header visible");
    let body_row0_0 = find_exact_galley_rect(&out0, "Row 0").expect("Row 0 body text visible");

    // Scroll right horizontally using MouseWheel delta.x < 0 inside the grid viewport.
    for _ in 0..4 {
        let wheel_ev = vec![
            egui::Event::PointerMoved(Pos2::new(260.0, 120.0)),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: Vec2::new(-240.0, 0.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, wheel_ev);
    }
    let (out1, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);

    let hdr_start_1 = find_exact_galley_rect(&out1, "Start").expect("Start header after scroll");
    let hdr_text_1 = find_exact_galley_rect(&out1, "Text").expect("Text header after scroll");
    let body_row0_1 = find_exact_galley_rect(&out1, "Row 0").expect("Row 0 after scroll");

    let hdr_dx = hdr_start_1.left() - hdr_start_0.left();
    let body_dx = body_row0_1.left() - body_row0_0.left();
    assert!(
        hdr_dx < -40.0,
        "horizontal scroll must shift column headers left, got hdr_dx={hdr_dx}"
    );
    assert!(
        (hdr_dx - body_dx).abs() < 1.5,
        "header dx ({hdr_dx}) and body row dx ({body_dx}) must scroll in pixel lockstep"
    );
    assert!(
        hdr_text_1.left() < screen.x - 160.0,
        "scrolling right must bring trailing Text column well into view: {hdr_text_1:?}"
    );

    // Also verify SecondSub mode enables horizontal scroll in 640px width and keeps Second synced.
    let second_sub = SecondSubController::from_script(script.clone(), None, SecondSubFormat::Ass);
    let mut state2 = SubtitleGridState::default();
    state2.row_height = 22.0;
    state2.model.columns.second = true;
    state2.sync_from_script(&script);
    let ctx2 = egui::Context::default();
    ctx2.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen2 = Vec2::new(640.0, 360.0);
    let (s_out0, _) = run_frame_with_max_h(
        &ctx2,
        &script,
        &mut state2,
        Some(&second_sub),
        &pal,
        &cat,
        screen2,
        280.0,
        vec![],
    );
    let s_hdr0 = find_exact_galley_rect(&s_out0, "Style").expect("Style header");
    let s_wheel = vec![
        egui::Event::PointerMoved(Pos2::new(260.0, 120.0)),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(-320.0, 0.0),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        },
    ];
    let _ = run_frame_with_max_h(
        &ctx2,
        &script,
        &mut state2,
        Some(&second_sub),
        &pal,
        &cat,
        screen2,
        280.0,
        s_wheel,
    );
    let (s_out1, _) = run_frame_with_max_h(
        &ctx2,
        &script,
        &mut state2,
        Some(&second_sub),
        &pal,
        &cat,
        screen2,
        280.0,
        vec![],
    );
    let s_hdr1 = find_exact_galley_rect(&s_out1, "Style").expect("Style header after hscroll");
    assert!(
        s_hdr1.left() < s_hdr0.left() - 40.0,
        "Second column layout must scroll horizontally cleanly"
    );
}

#[test]
fn w24_14_l8_overlap_line_num_wcag_aa_contrast_light_and_dark() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    sec.insert_event(
        0,
        AssEvent::dialogue(
            AssTime::from_cs(0),
            AssTime::from_cs(200),
            "Selected".to_owned(),
        ),
    );
    sec.insert_event(
        1,
        AssEvent::dialogue(
            AssTime::from_cs(50),
            AssTime::from_cs(150),
            "Overlaps".to_owned(),
        ),
    );

    let cat = Catalog::for_locale(Locale::En);
    let screen = Vec2::new(800.0, 300.0);

    for spec in [ThemeSpec::Light, ThemeSpec::Dark] {
        let mut state = SubtitleGridState::default();
        state.row_height = 22.0;
        state.sync_from_script(&script);
        state.model.click(0);

        let pal = theme::palette(spec);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);

        let (num2_rect, num2_col) =
            find_exact_galley_colored(&out, "2").expect("overlapping row #2 text");
        let mut bg_under_num2 = None;
        for clipped in &out.shapes {
            if let egui::Shape::Rect(r) = &clipped.shape
                && r.fill.a() == 255
                && r.rect.height() >= 14.0
                && r.rect.contains(num2_rect.center())
            {
                bg_under_num2 = Some(r.fill);
            }
        }
        let bg = bg_under_num2.expect("opaque background rect under row #2");
        let ratio = wcag_contrast_ratio(num2_col, bg);
        assert!(
            ratio >= 4.5,
            "{spec:?} overlapping `#` cell contrast {ratio:.2}:1 ({num2_col:?} on {bg:?}) must meet WCAG AA >= 4.5:1"
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)]
fn w24_l5_pagedown_pageup_advances_viewport_and_shift_range() {
    let (script, mut state) = setup_grid(24);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Vec2::new(800.0, 304.0);
    // Header (22px) + 12 visible rows (264px) -> 286px body container.
    let max_h = 22.0 + 12.0 * 22.0;

    let (out0, _) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        vec![],
    );
    let row0_rect = find_exact_galley_rect(&out0, "Row 0").expect("Row 0 visible initially");

    // Click Row 0 to activate it.
    let (_, act_click) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        left_click_events(row0_rect.center()),
    );
    assert_eq!(
        act_click,
        Some(GridAction::SelectionChanged { active: Some(0) })
    );

    // Press PageDown once -> must move active row AND visibly advance the viewport page.
    let (_, act_pgdn) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        key_events(egui::Key::PageDown, false),
    );
    let active_after_pgdn = match act_pgdn {
        Some(GridAction::SelectionChanged { active: Some(r) }) => r,
        other => panic!("expected SelectionChanged on PageDown, got {other:?}"),
    };
    assert!(
        active_after_pgdn >= 10,
        "PageDown from row 0 must jump at least a page, got {active_after_pgdn}"
    );
    let (out_pgdn, _) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        vec![],
    );
    assert!(
        state.model.scroll_y > 0.0 && !has_galley_text(&out_pgdn, "Row 0"),
        "PageDown must scroll viewport down so Row 0 leaves top (scroll_y={})",
        state.model.scroll_y
    );
    assert!(
        find_exact_galley_rect(&out_pgdn, &format!("Row {active_after_pgdn}")).is_some(),
        "new active row {active_after_pgdn} must remain visible after PageDown scroll"
    );

    // Press PageUp -> must step back to Row 0 and return scroll_y to 0.0.
    let (_, act_pgup) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        key_events(egui::Key::PageUp, false),
    );
    assert_eq!(
        act_pgup,
        Some(GridAction::SelectionChanged { active: Some(0) })
    );
    let (out_pgup, _) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        vec![],
    );
    assert!(
        state.model.scroll_y.abs() < 0.5 && has_galley_text(&out_pgup, "Row 0"),
        "PageUp must scroll back to top (scroll_y={})",
        state.model.scroll_y
    );

    // Shift+PageDown extends range selection cleanly and scrolls.
    let (_, _) = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        key_events(egui::Key::PageDown, true),
    );
    let _ = run_frame_with_max_h(
        &ctx,
        &script,
        &mut state,
        None,
        &pal,
        &cat,
        screen,
        max_h,
        vec![],
    );
    assert_eq!(
        state.model.selected_count(),
        active_after_pgdn + 1,
        "Shift+PageDown must extend selection from row 0 through {active_after_pgdn}"
    );
    assert!(state.model.scroll_y > 0.0);
}

#[test]
fn w24_11_has_clipboard_ctx_shortcuts_and_fold_helpers() {
    let (script, mut state) = setup_grid(6);
    state.has_video = true;
    state.has_clipboard = Some(false);
    state.ctx_shortcuts.split_before = "Alt+B".to_owned();
    state.ctx_shortcuts.duplicate = "Ctrl+Shift+Y".to_owned();

    // Fold helper methods directly check filtered vs contiguous states and membership.
    state.model.set_filter_mask(Some(vec![1, 1, 0, 1, 1, 1]));
    state.model.click(1);
    state.model.shift_click(3);
    assert!(!state.model.can_create_fold_from_selection());
    state.model.set_filter_mask(None);
    state.model.click(1);
    state.model.shift_click(3);
    assert!(state.model.can_create_fold_from_selection());
    assert!(state.model.create_fold_from_selection());
    assert!(state.model.has_fold_at(1));
    assert!(state.model.has_fold_at(2));
    assert!(!state.model.has_fold_at(0));

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = Vec2::new(900.0, 700.0);
    let (out0, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let row1_rect = find_exact_galley_rect(&out0, "Row 1").expect("Row 1 visible");
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(row1_rect.center()),
    );
    let (out_menu, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(has_galley_text(&out_menu, "Alt+B"));
    assert!(has_galley_text(&out_menu, "Ctrl+Shift+Y"));

    // Clipboard disabled (has_clipboard = Some(false)) disables Paste Lines & Paste Lines Over...
    let paste_rect = find_exact_galley_rect(&out_menu, "Paste Lines").expect("Paste row");
    let (_, act_paste) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(paste_rect.center()),
    );
    assert_eq!(act_paste, None);

    state.has_clipboard = Some(true);
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(row1_rect.center()),
    );
    let (out_menu2, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let paste_rect2 = find_exact_galley_rect(&out_menu2, "Paste Lines").expect("Paste row 2");
    let (_, act_paste2) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(paste_rect2.center()),
    );
    assert_eq!(act_paste2, Some(GridAction::Command("edit/line/paste")));
}
