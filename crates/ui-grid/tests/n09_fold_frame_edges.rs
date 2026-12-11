use ass_core::{AssEvent, AssTime, EventKind, ScriptFile};
use grid_model::{FoldRange, LineFilter};
use i18n_catalog::{Catalog, Locale};
use theme::ThemeSpec;
use ui_grid::{SubtitleGridState, show_subtitle_grid_with_second_sub};

fn count_horizontal_fold_edges(
    out: &egui::FullOutput,
    pal: &theme::Palette,
) -> Vec<(f32, f32, f32)> {
    let border_col = egui::Color32::from_rgba_unmultiplied(
        pal.grid_fold_frame_border.r,
        pal.grid_fold_frame_border.g,
        pal.grid_fold_frame_border.b,
        pal.grid_fold_frame_border.a,
    );
    let mut edges = Vec::new();
    for clipped in &out.shapes {
        if let egui::epaint::Shape::LineSegment { points, stroke } = &clipped.shape
            && stroke.color == border_col
            && (stroke.width - 1.5).abs() < 0.1
            && (points[0].y - points[1].y).abs() < 0.1
            && (points[1].x - points[0].x).abs() > 20.0
        {
            edges.push((points[0].y, points[0].x, points[1].x));
        }
    }
    edges.sort_by(|a, b| a.0.total_cmp(&b.0));
    edges
}

fn render_grid_frame(
    ctx: &egui::Context,
    script: &ScriptFile,
    state: &mut SubtitleGridState,
    pal: &theme::Palette,
    cat: &Catalog,
    viewport_h: f32,
    scroll_dy: Option<f32>,
) -> Vec<(f32, f32, f32)> {
    let mut raw = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            egui::Vec2::new(900.0, viewport_h),
        )),
        ..Default::default()
    };
    if let Some(dy) = scroll_dy {
        raw.events.push(egui::Event::PointerMoved(egui::Pos2::new(
            200.0,
            viewport_h * 0.5,
        )));
        raw.events.push(egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: egui::Vec2::new(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: egui::Modifiers::NONE,
        });
    }
    let mut out = ctx.run_ui(raw, |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            let _ = show_subtitle_grid_with_second_sub(ui, script, state, None, None, pal, cat);
        });
    });
    out.textures_delta.clear();
    count_horizontal_fold_edges(&out, pal)
}

#[allow(clippy::too_many_lines)]
#[test]
fn n09_open_fold_top_and_bottom_edges_with_nested_collapsed_and_filters() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    // 0: outside before
    // 1..=6: outer fold (1 is Comment, 2 is Karaoke, 3 is Dialogue, 4..=6 is inner fold)
    // 7..=15: outside after
    for i in 0..16u32 {
        let mut ev = if i == 2 {
            let mut k = AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                format!(r"{{\k20}}karaoke-{i}"),
            );
            k.set_effect("karaoke".to_string());
            k
        } else {
            AssEvent::dialogue(
                AssTime::from_cs(i * 100),
                AssTime::from_cs(i * 100 + 80),
                if i == 3 {
                    "keep-me-3".to_string()
                } else {
                    format!("line-{i}")
                },
            )
        };
        if i == 1 || i == 6 {
            ev.set_kind(EventKind::Comment);
        }
        sec.insert_event(i as usize, ev);
    }

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);
    let ctx = egui::Context::default();
    ctx.set_fonts(ui_theme::build_font_definitions(
        &ui_theme::FontConfig::default(),
    ));

    // 1. Nested fold: outer 1..=6 expanded, inner 4..=6 collapsed -> whole outer group is visible,
    //    so BOTH top and bottom horizontal edges must be drawn (2 edges).
    let mut state = SubtitleGridState::default();
    state.row_height = 22.0;
    state.sync_from_script(&script);
    state.model.set_folds(vec![
        FoldRange {
            id: 1,
            start: 1,
            end: 6,
            collapsed: false,
        },
        FoldRange {
            id: 2,
            start: 4,
            end: 6,
            collapsed: true,
        },
    ]);
    let edges = render_grid_frame(&ctx, &script, &mut state, &pal, &cat, 400.0, None);
    assert_eq!(
        edges.len(),
        2,
        "nested collapsed inner fold at end should still show both top and bottom outer fold edges, got {edges:?}"
    );

    // 2. LineFilter::Dialogue hides row 1 (f.start, Comment) and row 6 (f.end, Comment),
    //    while outer fold 1..=6 is expanded.
    state.model.set_folds(vec![FoldRange {
        id: 1,
        start: 1,
        end: 6,
        collapsed: false,
    }]);
    state.set_line_filter(LineFilter::Dialogue, &script);
    let edges = render_grid_frame(&ctx, &script, &mut state, &pal, &cat, 400.0, None);
    assert_eq!(
        edges.len(),
        2,
        "LineFilter::Dialogue hiding f.start/f.end should still show both fold edges when whole shown group is visible, got {edges:?}"
    );

    // 3. LineFilter::Karaoke: only row 2 is shown inside fold 1..=6 (f.start=1 and f.end=6 hidden).
    state.set_line_filter(LineFilter::Karaoke, &script);
    let edges = render_grid_frame(&ctx, &script, &mut state, &pal, &cat, 400.0, None);
    assert_eq!(
        edges.len(),
        2,
        "LineFilter::Karaoke hiding f.start/f.end should still show both fold edges, got {edges:?}"
    );

    // 4. Quick filter: only row 3 ("keep-me-3") is shown inside fold 1..=6.
    state.set_line_filter(LineFilter::All, &script);
    state.filter.text = "keep-me-3".to_string();
    state.apply_quick_filter(&script);
    let edges = render_grid_frame(&ctx, &script, &mut state, &pal, &cat, 400.0, None);
    assert_eq!(
        edges.len(),
        2,
        "quick filter hiding f.start/f.end should still show both fold edges, got {edges:?}"
    );

    // 5. Scrolling 1 row past each end:
    //    Use LineFilter::Dialogue (hides row 1 and row 6; shown rows in fold 1..=6 are 2, 3, 4, 5).
    //    Viewport 110px: header (22) + ~3-4 body rows.
    //    At scroll=0, shown rows 0, 2, 3 are visible (row 4/5 off bottom) -> top edge (row 2) visible, bottom edge hidden => 1 edge.
    let mut scroll_state = SubtitleGridState::default();
    scroll_state.row_height = 22.0;
    scroll_state.sync_from_script(&script);
    scroll_state.model.set_folds(vec![FoldRange {
        id: 1,
        start: 1,
        end: 6,
        collapsed: false,
    }]);
    scroll_state.set_line_filter(LineFilter::Dialogue, &script);
    let edges_bot_clipped =
        render_grid_frame(&ctx, &script, &mut scroll_state, &pal, &cat, 120.0, None);
    assert_eq!(
        edges_bot_clipped.len(),
        1,
        "when bottom shown row (row 5) is clipped below viewport, only top edge should show, got {edges_bot_clipped:?}"
    );
    // Scroll down 3 rows (one MouseWheel event per row): row 2 & 3 clipped above viewport, row 4 & 5 visible -> only bottom edge should show => 1 edge.
    for _ in 0..3 {
        let _ = render_grid_frame(
            &ctx,
            &script,
            &mut scroll_state,
            &pal,
            &cat,
            120.0,
            Some(-22.0),
        );
    }
    let edges_top_clipped =
        render_grid_frame(&ctx, &script, &mut scroll_state, &pal, &cat, 120.0, None);
    assert_eq!(
        edges_top_clipped.len(),
        1,
        "when top shown row (row 2) is clipped above viewport, only bottom edge should show, got {edges_top_clipped:?}"
    );
    assert!(
        edges_top_clipped[0].0 > edges_bot_clipped[0].0 + 10.0,
        "bottom edge y ({}) should be below top edge y ({})",
        edges_top_clipped[0].0,
        edges_bot_clipped[0].0
    );
}
