use ass_core::{AssEvent, AssTime, ScriptFile};
use egui::epaint::{ClippedShape, Mesh, Shape, TessellationOptions, Tessellator};
use egui::{Pos2, RawInput, Rect, Stroke, Vec2};
use grid_model::FoldRange;
use i18n_catalog::{Catalog, Locale};
use theme::ThemeSpec;
use ui_grid::{SubtitleGridState, show_subtitle_grid_with_second_sub};

fn tessellate_single_shape(shape: Shape, ppp: f32, feathering: bool) -> Mesh {
    let mut opts = TessellationOptions {
        feathering,
        ..Default::default()
    };
    let _ = &mut opts;
    let mut tess = Tessellator::new(ppp, opts, [1, 1], Vec::new());
    let mut out = Vec::new();
    tess.tessellate_clipped_shape(ClippedShape::new(Rect::EVERYTHING, shape), &mut out);
    let mut combined = Mesh::default();
    for prim in out {
        if let egui::epaint::Primitive::Mesh(m) = prim.primitive {
            combined.append(m);
        }
    }
    combined
}

#[allow(clippy::too_many_lines)]
#[test]
fn n08_fold_triangle_matches_convex_polygon_tessellation() {
    let mut script = ScriptFile::new_default();
    let sec = script.ensure_events_section_mut();
    for i in 0..6 {
        sec.insert_event(
            i,
            AssEvent::dialogue(
                AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 100),
                AssTime::from_cs(u32::try_from(i).unwrap_or(0) * 100 + 80),
                format!("Line {i}"),
            ),
        );
    }

    let pal = theme::palette(ThemeSpec::Dark);
    let cat = Catalog::for_locale(Locale::En);

    for &ppp in &[1.0f32, 1.25, 1.5, 2.0] {
        for &feathering in &[true, false] {
            for &collapsed in &[false, true] {
                let ctx = egui::Context::default();
                ctx.set_fonts(ui_theme::build_font_definitions(
                    &ui_theme::FontConfig::default(),
                ));
                ctx.options_mut(|o| {
                    o.tessellation_options.feathering = feathering;
                });
                let mut state = SubtitleGridState::default();
                state.row_height = 22.0;
                state.sync_from_script(&script);
                state.model.set_folds(vec![FoldRange {
                    id: 1,
                    start: 0,
                    end: 3,
                    collapsed,
                }]);

                let raw = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(900.0, 320.0))),
                    viewports: [(
                        egui::ViewportId::ROOT,
                        egui::ViewportInfo {
                            native_pixels_per_point: Some(ppp),
                            ..Default::default()
                        },
                    )]
                    .into_iter()
                    .collect(),
                    ..Default::default()
                };

                let mut out = ctx.run_ui(raw, |ui| {
                    egui::CentralPanel::default().show(ui, |ui| {
                        let _ = show_subtitle_grid_with_second_sub(
                            ui, &script, &mut state, None, None, &pal, &cat,
                        );
                    });
                });
                out.textures_delta.clear();

                // Find row 0 rect to get exact mx/my.
                let mut row_rects: Vec<Rect> = out
                    .shapes
                    .iter()
                    .filter_map(|c| {
                        if let Shape::Rect(r) = &c.shape
                            && r.rect.width() > 200.0
                            && (r.rect.height() - state.row_height).abs() < 0.5
                            && r.fill != egui::Color32::TRANSPARENT
                        {
                            Some(r.rect)
                        } else {
                            None
                        }
                    })
                    .collect();
                row_rects.sort_by(|a, b| a.top().total_cmp(&b.top()));
                let row0_rect = row_rects[1];

                // Find the fold triangle Shape::Mesh in `out.shapes`.
                let fold_mesh = out.shapes.iter().find_map(|c| {
                    if let Shape::Mesh(m) = &c.shape
                        && m.vertices.len() >= 3
                        && m.indices.len() >= 3
                    {
                        Some((**m).clone())
                    } else {
                        None
                    }
                });
                let actual = fold_mesh.unwrap_or_else(|| {
                    panic!(
                        "expected Shape::Mesh for fold triangle (ppp={ppp}, feathering={feathering}, collapsed={collapsed})"
                    )
                });

                let color = actual.vertices[0].color;
                let mx = row0_rect.left() + if collapsed { 8.5 } else { 7.5 };
                let my = row0_rect.center().y;
                let pts = if collapsed {
                    vec![
                        Pos2::new(mx - 2.5, my - 3.5),
                        Pos2::new(mx + 3.0, my),
                        Pos2::new(mx - 2.5, my + 3.5),
                    ]
                } else {
                    vec![
                        Pos2::new(mx - 3.5, my - 2.0),
                        Pos2::new(mx + 3.5, my - 2.0),
                        Pos2::new(mx, my + 3.0),
                    ]
                };
                let expected = tessellate_single_shape(
                    Shape::convex_polygon(pts, color, Stroke::NONE),
                    ppp,
                    feathering,
                );
                assert_eq!(
                    actual.vertices.len(),
                    expected.vertices.len(),
                    "vertex count mismatch (ppp={ppp}, feathering={feathering}, collapsed={collapsed})"
                );
                assert_eq!(
                    actual.indices, expected.indices,
                    "index mismatch (ppp={ppp}, feathering={feathering}, collapsed={collapsed})"
                );
                for (i, (av, ev)) in actual
                    .vertices
                    .iter()
                    .zip(expected.vertices.iter())
                    .enumerate()
                {
                    assert!(
                        (av.pos - ev.pos).length() < 0.01,
                        "vertex {i} pos mismatch: {:?} vs {:?} (ppp={ppp}, feathering={feathering}, collapsed={collapsed})",
                        av.pos,
                        ev.pos
                    );
                    assert_eq!(
                        av.color, ev.color,
                        "vertex {i} color mismatch (ppp={ppp}, feathering={feathering}, collapsed={collapsed})"
                    );
                }
            }
        }
    }
}
