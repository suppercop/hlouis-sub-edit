use ass_core::{AssEvent, AssTime, ScriptFile};
use i18n_catalog::{Catalog, Locale};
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

fn run_frame(
    ctx: &egui::Context,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    pal: &theme::Palette,
    cat: &Catalog,
    screen_size: egui::Vec2,
    events: Vec<egui::Event>,
) -> (egui::FullOutput, Option<GridAction>) {
    let raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen_size)),
        events,
        ..Default::default()
    };
    let mut action = None;
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            ui.set_max_height(screen_size.y * 0.65);
            action = show_subtitle_grid_with_second_sub(ui, script, state, None, None, pal, cat);
        });
    });
    out.textures_delta.clear();
    (out, action)
}

fn has_galley_text(out: &egui::FullOutput, needle: &str) -> bool {
    ui_theme::galley_check::text_galleys(&out.shapes)
        .iter()
        .any(|g| g.job.text.contains(needle))
}

fn find_galley_rect(out: &egui::FullOutput, needle: &str) -> Option<egui::Rect> {
    for clipped in &out.shapes {
        if let egui::epaint::Shape::Text(t) = &clipped.shape
            && t.galley.job.text.contains(needle)
        {
            return Some(egui::Rect::from_min_size(t.pos, t.galley.size()));
        }
    }
    None
}

fn right_click_events(pos: egui::Pos2) -> Vec<egui::Event> {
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

fn left_press_events(pos: egui::Pos2) -> Vec<egui::Event> {
    vec![
        egui::Event::PointerMoved(pos),
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        },
    ]
}

#[test]
fn n07_outside_press_closes_esc_closes_and_right_click_moves() {
    let (script, mut state) = setup_grid(20);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Vec2::new(900.0, 700.0);

    // Warmup frame.
    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);

    // 1. Right-click row 0 at (120, 42) -> menu opens; opening right-click must NOT close it.
    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(120.0, 290.0)),
    );
    let (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out, "Insert (before)"),
        "context menu should open on right-click"
    );
    let top_row0 = find_galley_rect(&out, "Insert (before)").unwrap();

    // 2. Right-click another row (row 2 at y=84) -> menu moves to row 2 and stays open.
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(120.0, 380.0)),
    );
    let (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out, "Insert (before)"),
        "right-clicking another row should keep menu open"
    );
    let top_row2 = find_galley_rect(&out, "Insert (before)").unwrap();
    assert!(
        top_row2.top() > top_row0.top(),
        "right-clicking row 2 should move menu down from {} to {}",
        top_row0.top(),
        top_row2.top()
    );

    // 3. Press outside the grid & outside the menu (e.g. y = 620, simulating edit box/video area) -> must close.
    let (out, _) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_press_events(egui::Pos2::new(750.0, 620.0)),
    );
    // Run one settled frame so any close command takes effect cleanly.
    let (out_settled, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        !has_galley_text(&out, "Insert (before)")
            || !has_galley_text(&out_settled, "Insert (before)"),
        "pressing outside menu (edit box / video area) must close context menu"
    );
    assert!(
        !has_galley_text(&out_settled, "Insert (before)"),
        "context menu remained open after outside press"
    );

    // 4. Re-open and press Esc -> must close.
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(120.0, 40.0)),
    );
    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: Some(egui::Key::Escape),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    let (out_after_esc, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        !has_galley_text(&out_after_esc, "Insert (before)"),
        "Esc must close context menu"
    );
}

#[test]
fn n07_short_window_scrolls_to_delete_and_first_frame_height_no_jump() {
    let (script, mut state) = setup_grid(20);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    // Part (3): First frame height estimate must match real height so menu does not jump between frame 1 and frame 2.
    {
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = egui::Vec2::new(900.0, 650.0);
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            right_click_events(egui::Pos2::new(120.0, 380.0)),
        );
        let (out1, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let top1 = find_galley_rect(&out1, "Insert (before)").expect("frame 1 Insert (before)");
        let (out2, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
        let top2 = find_galley_rect(&out2, "Insert (before)").expect("frame 2 Insert (before)");
        assert!(
            (top1.top() - top2.top()).abs() <= 2.0,
            "first-frame menu jumped vertically from {} to {} due to stale 500.0 height estimate",
            top1.top(),
            top2.top()
        );
    }

    // Part (2): Short window (280px, simulating 200-250% scaling): ScrollArea lets user scroll down to Delete Lines.
    {
        let mut short_state = SubtitleGridState::default();
        short_state.row_height = 22.0;
        short_state.sync_from_script(&script);
        let ctx = egui::Context::default();
        ctx.set_fonts(ui_theme::build_font_definitions(
            &ui_theme::FontConfig::default(),
        ));
        let screen = egui::Vec2::new(900.0, 280.0);
        let _ = run_frame(&ctx, &script, &mut short_state, &pal, &cat, screen, vec![]);
        let _ = run_frame(
            &ctx,
            &script,
            &mut short_state,
            &pal,
            &cat,
            screen,
            right_click_events(egui::Pos2::new(120.0, 80.0)),
        );
        let (out_open, _) = run_frame(&ctx, &script, &mut short_state, &pal, &cat, screen, vec![]);
        let insert_rect =
            find_galley_rect(&out_open, "Insert (before)").expect("Insert (before) visible");
        let menu_hover = egui::Pos2::new(insert_rect.center().x, insert_rect.center().y + 40.0);
        // Scroll down inside the context menu.
        for _ in 0..8 {
            let _ = run_frame(
                &ctx,
                &script,
                &mut short_state,
                &pal,
                &cat,
                screen,
                vec![
                    egui::Event::PointerMoved(menu_hover),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::Vec2::new(0.0, -60.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        let (out_scrolled, _) =
            run_frame(&ctx, &script, &mut short_state, &pal, &cat, screen, vec![]);
        let del_rect = find_galley_rect(&out_scrolled, "Delete Lines")
            .expect("Delete Lines should be reachable by scrolling in short window");
        assert!(
            del_rect.bottom() <= screen.y,
            "Delete Lines ({del_rect:?}) must be inside viewport height {} after scrolling",
            screen.y
        );
    }
}

fn left_click_events(pos: egui::Pos2) -> Vec<egui::Event> {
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

fn find_exact_galley_rect(out: &egui::FullOutput, exact: &str) -> Option<egui::Rect> {
    for clipped in &out.shapes {
        if let egui::epaint::Shape::Text(t) = &clipped.shape
            && t.galley.job.text == exact
        {
            return Some(egui::Rect::from_min_size(t.pos, t.galley.size()));
        }
    }
    None
}

#[test]
fn n07_folding_submenu_click_runs_command_outside_main_rect() {
    let (script, mut state) = setup_grid(20);
    state.model.click(15);
    state.model.shift_click(16);
    assert!(state.model.create_fold_from_selection());
    state.model.click(0);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Vec2::new(900.0, 700.0);

    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(120.0, 290.0)),
    );
    let (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let main_row = find_galley_rect(&out, "Insert (before)").expect("main menu open");
    let folding_row = find_exact_galley_rect(&out, "Folding").expect("Folding row");

    // Hover over "Folding" to open its submenu.
    for _ in 0..3 {
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            vec![egui::Event::PointerMoved(folding_row.center())],
        );
    }
    let (out_sub, _) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        vec![egui::Event::PointerMoved(folding_row.center())],
    );
    let expand_all_rect =
        find_galley_rect(&out_sub, "Expand All").expect("Folding submenu Expand All");
    assert!(
        expand_all_rect.left() > main_row.right() + 10.0,
        "submenu entry {expand_all_rect:?} should lie outside main menu horizontal span {main_row:?}"
    );

    // Click the submenu entry (press + release) and verify the command runs.
    let (_out_click, act_click) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(expand_all_rect.center()),
    );
    assert_eq!(
        act_click,
        Some(GridAction::Command("grid/fold/expand_all")),
        "clicking Folding submenu entry must fire command instead of closing as outside press"
    );
}

#[test]
fn n07_folding_submenu_works_inside_scroll_area_in_low_window() {
    let (script, mut state) = setup_grid(20);
    state.model.click(15);
    state.model.shift_click(16);
    assert!(state.model.create_fold_from_selection());
    state.model.click(0);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    // Low window height (280px) triggers vertical ScrollArea on the context menu.
    let screen = egui::Vec2::new(900.0, 280.0);

    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(120.0, 100.0)),
    );
    let (mut out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    let main_row = find_galley_rect(&out, "Insert (before)").expect("main menu open");

    // Scroll inside the menu until "Folding" is comfortably inside the ScrollArea viewport.
    for _ in 0..8 {
        if find_exact_galley_rect(&out, "Folding").is_some_and(|r| r.bottom() <= screen.y - 24.0) {
            break;
        }
        let scroll_ev = vec![
            egui::Event::PointerMoved(main_row.center()),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: egui::Vec2::new(0.0, -80.0),
                phase: egui::TouchPhase::Move,
                source: egui::MouseWheelSource::Unknown,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, scroll_ev);
    }
    // Let ScrollArea settle before reading the final row rect.
    for _ in 0..4 {
        (out, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    }
    let folding_row =
        find_exact_galley_rect(&out, "Folding").expect("Folding visible after scroll");

    for _ in 0..3 {
        let _ = run_frame(
            &ctx,
            &script,
            &mut state,
            &pal,
            &cat,
            screen,
            vec![egui::Event::PointerMoved(folding_row.center())],
        );
    }
    let (out_sub, _) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        vec![egui::Event::PointerMoved(folding_row.center())],
    );
    let expand_all_rect =
        find_galley_rect(&out_sub, "Expand All").expect("Folding submenu Expand All in low window");
    let (_, act_click) = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        left_click_events(expand_all_rect.center()),
    );
    assert_eq!(
        act_click,
        Some(GridAction::Command("grid/fold/expand_all")),
        "clicking Folding submenu inside ScrollArea must fire command"
    );
}

#[test]
fn n07_right_click_near_window_edge_does_not_close_menu() {
    let (script, mut state) = setup_grid(20);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Vec2::new(900.0, 700.0);

    let _ = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    // Right-click near bottom-right of the grid area (860, 410) so menu clamps inward.
    let _ = run_frame(
        &ctx,
        &script,
        &mut state,
        &pal,
        &cat,
        screen,
        right_click_events(egui::Pos2::new(860.0, 410.0)),
    );
    let (out1, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out1, "Insert (before)"),
        "menu must open and stay open when right-clicked near window edge"
    );
    let (out2, _) = run_frame(&ctx, &script, &mut state, &pal, &cat, screen, vec![]);
    assert!(
        has_galley_text(&out2, "Insert (before)"),
        "menu must remain open on settled frame after edge right-click"
    );
}

#[test]
fn n07_outside_press_still_clicks_widget_under_pointer() {
    let (script, mut state) = setup_grid(20);
    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));
    let screen = egui::Vec2::new(900.0, 700.0);

    let mut btn_clicked_count = 0usize;

    let mut run_with_btn = |events: Vec<egui::Event>| {
        let mut rect = egui::Rect::NOTHING;
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, screen)),
            events,
            ..Default::default()
        };
        let mut out = ctx.run_ui(raw, |ui| {
            let resp = egui::Area::new(egui::Id::unique("ext_widget"))
                .fixed_pos(egui::Pos2::new(650.0, 550.0))
                .show(ui.ctx(), |ui| ui.button("External Widget"))
                .inner;
            rect = resp.rect;
            if resp.clicked() {
                btn_clicked_count += 1;
            }
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_height(screen.y * 0.65);
                let _ = show_subtitle_grid_with_second_sub(
                    ui, &script, &mut state, None, None, &pal, &cat,
                );
            });
        });
        out.textures_delta.clear();
        (out, rect)
    };

    // Warmup and open context menu.
    let _ = run_with_btn(vec![]);
    let _ = run_with_btn(right_click_events(egui::Pos2::new(120.0, 200.0)));
    let (out_open, btn_rect) = run_with_btn(vec![]);
    assert!(has_galley_text(&out_open, "Insert (before)"));

    // Move pointer over the external button, then press and release on the next frame.
    let _ = run_with_btn(vec![egui::Event::PointerMoved(btn_rect.center())]);
    let _ = run_with_btn(left_click_events(btn_rect.center()));
    let (out_after, _) = run_with_btn(vec![]);
    assert!(
        !has_galley_text(&out_after, "Insert (before)"),
        "outside click on external widget must close context menu"
    );
    assert_eq!(
        btn_clicked_count, 1,
        "external widget under the outside press must still receive the click"
    );
}
